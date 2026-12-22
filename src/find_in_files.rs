//! Find in Files (Cmd-Shift-F): text, or a pattern, looked for in every
//! file of the selected worktree, listed by file with the lines it's on.
//! Clicking a line opens the file with the match selected.
//!
//! The files are Git's list, as Go to File reads it: tracked and new, not
//! ignored, so `node_modules` and `target` aren't searched. Each search
//! reads it afresh, then the files, in the background on every core, with
//! the `regex` crate. A newer search stops an older one still running.
//! Files bigger than [`MAX_FILE`], or that aren't UTF-8 text, are skipped,
//! and the list stops at [`MAX_HITS`] lines.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, HighlightStyle,
    SharedString, StyledText, Subscription, Task, UniformListScrollHandle, Window, div, px,
    uniform_list,
};
use regex::{Regex, RegexBuilder};

use crate::file_icons;
use crate::icons::Icon;
use crate::text_input::{TextInput, TextInputEvent};
use crate::theme;

/// The most matching lines listed. Past these, the list says it stopped.
pub const MAX_HITS: usize = 2000;
/// Bigger files aren't searched: they're generated, or data.
pub const MAX_FILE: u64 = 4 * 1024 * 1024;
/// How much of a long line is shown around its first match, in characters.
const SHOWN_CHARS: usize = 200;
/// How much of a line before its first match is shown, at most.
const BEFORE: usize = 16;
/// How long typing pauses before a search starts.
const DEBOUNCE: Duration = Duration::from_millis(200);
const ROW: f32 = 24.;

/// What to look for, and how.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Query {
    pub text: String,
    pub match_case: bool,
    pub whole_word: bool,
    /// The text is a pattern (Rust's `regex` syntax), not text to match as
    /// typed.
    pub regex: bool,
}

impl Query {
    /// The pattern to match lines with, or why the text isn't one. This
    /// can take tens of milliseconds for a pattern with large repeats, so
    /// it's not for the UI thread.
    pub fn pattern(&self) -> Result<Regex, String> {
        let build = |pattern: &str| {
            RegexBuilder::new(pattern)
                .case_insensitive(!self.match_case)
                .build()
                .map_err(|error| {
                    // The library's message ends with the reason, after a
                    // picture of where in the pattern it is.
                    let message = error.to_string();
                    let reason = message
                        .lines()
                        .rev()
                        .find(|l| !l.trim().is_empty())
                        .unwrap_or("not a pattern")
                        .trim_start_matches("error: ")
                        .to_string();
                    format!("Not a pattern: {reason}")
                })
        };
        let pattern = if self.regex {
            self.text.clone()
        } else {
            regex::escape(&self.text)
        };
        if !self.whole_word {
            return build(&pattern);
        }
        // Wrapped, a pattern that isn't one can become one that means
        // something else: `a)|(b` gives `\b(?:a)|(b)\b`. So what was typed
        // is checked alone first.
        if self.regex {
            build(&pattern)?;
        }
        build(&format!(r"\b(?:{pattern})\b"))
    }
}

/// Which files are searched, from the "files to include" and "files to
/// exclude" fields: globs separated by commas, as in VS Code. A pattern
/// with no `/` at its start matches at any depth (`*.ts`, `tests`); one
/// starting `./` or `/` is from the worktree's top (`./src/*.rs`). A
/// pattern that names a folder takes in everything inside it; ending in
/// `/`, it names only a folder.
#[derive(Debug, Default)]
pub struct Filter {
    include: Option<GlobSet>,
    exclude: Option<GlobSet>,
}

impl Filter {
    pub fn new(include: &str, exclude: &str) -> Result<Self, String> {
        Ok(Self {
            include: globs(include).map_err(|e| format!("Files to include: {e}"))?,
            exclude: globs(exclude).map_err(|e| format!("Files to exclude: {e}"))?,
        })
    }

    /// Whether the file at `path`, in the worktree, is searched.
    pub fn keeps(&self, path: &Path) -> bool {
        self.include.as_ref().is_none_or(|set| set.is_match(path))
            && !self.exclude.as_ref().is_some_and(|set| set.is_match(path))
    }
}

/// The globs in `text`, or None if it has none.
fn globs(text: &str) -> Result<Option<GlobSet>, String> {
    let mut set = GlobSetBuilder::new();
    let mut any = false;
    for pattern in split_patterns(text) {
        // A trailing slash means a folder only, not a file of that name.
        let folder_only = pattern.ends_with('/');
        let pattern = pattern.trim_end_matches('/');
        // The worktree itself (`./`, `/` or `.`): every file in it.
        if pattern.is_empty() || pattern == "." {
            set.add(glob("**")?);
            any = true;
            continue;
        }
        let pattern = match pattern
            .strip_prefix("./")
            .or_else(|| pattern.strip_prefix('/'))
        {
            Some(rooted) => rooted.to_string(),
            // Already at any depth: `**` as a whole first part, not
            // `**foo.rs`, which globset reads as `*foo.rs` at the top.
            None if pattern == "**" || pattern.starts_with("**/") => pattern.to_string(),
            None => format!("**/{pattern}"),
        };
        if pattern.is_empty() {
            continue;
        }
        // Everything in it, if it's a folder, and the pattern itself, if
        // it can be a file.
        let inside = format!("{pattern}/**");
        let globs = if folder_only {
            vec![inside]
        } else {
            vec![pattern, inside]
        };
        for pattern in globs {
            set.add(glob(&pattern)?);
        }
        any = true;
    }
    if !any {
        return Ok(None);
    }
    set.build().map(Some).map_err(|e| e.to_string())
}

fn glob(pattern: &str) -> Result<globset::Glob, String> {
    GlobBuilder::new(pattern)
        .literal_separator(true)
        // As the file system: a name's case doesn't matter on macOS and
        // Windows.
        .case_insensitive(cfg!(any(target_os = "macos", target_os = "windows")))
        .build()
        .map_err(|e| format!("not a pattern: {}", e.kind()))
}

/// The patterns in `text`: split at commas, but not at those that are
/// part of a glob: in braces (`*.{ts,tsx}`), in a class (`[a,b].rs`), or
/// escaped (`report\,final.md`, except on Windows, where `\` separates
/// folders and globset doesn't escape with it).
fn split_patterns(text: &str) -> Vec<&str> {
    let escapes = cfg!(not(windows));
    let mut patterns = Vec::new();
    let (mut depth, mut start) = (0usize, 0);
    // In a class: how many characters it has so far, and whether it
    // starts with `!` or `^`, which negates it. Only its first character
    // can do that; and a `]` first, or after that one, is a character,
    // not its end.
    let mut class: Option<(usize, bool)> = None;
    let mut chars = text.char_indices();
    while let Some((ix, c)) = chars.next() {
        // In a class, `\` is a character as any other, as globset reads it.
        if let Some((n, negated)) = class.as_mut() {
            if *n == 0 && !*negated && (c == '!' || c == '^') {
                *negated = true;
            } else if c == ']' && *n > 0 {
                class = None;
            } else {
                *n += 1;
            }
            continue;
        }
        if escapes && c == '\\' {
            chars.next();
            continue;
        }
        match c {
            '[' => class = Some((0, false)),
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                patterns.push(&text[start..ix]);
                start = ix + 1;
            }
            _ => {}
        }
    }
    patterns.push(&text[start..]);
    patterns
        .into_iter()
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .collect()
}

/// A line with a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    /// Counted from 0.
    pub line: usize,
    /// The line as shown: leading spaces dropped, a long one cut around its
    /// first match.
    pub shown: SharedString,
    /// The matches in `shown`, in bytes.
    pub ranges: Vec<Range<usize>>,
    /// The first match in the line itself, in bytes, to select on opening.
    pub at: Range<usize>,
}

/// A file's matching lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileHits {
    /// In the worktree.
    pub path: PathBuf,
    pub hits: Vec<Hit>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Found {
    pub files: Vec<FileHits>,
    /// Matching lines in all, up to [`MAX_HITS`].
    pub lines: usize,
    /// It stopped at [`MAX_HITS`]: there are more.
    pub capped: bool,
}

/// Looks for `pattern` in `files`, in the worktree at `root`, on every
/// core. Stops early once `cancel` is set, with what it has.
pub fn search(root: &Path, files: &[PathBuf], pattern: &Regex, cancel: &AtomicBool) -> Found {
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .min(16);
    let next = AtomicUsize::new(0);
    let budget = Budget {
        taken: AtomicUsize::new(0),
        capped: AtomicBool::new(false),
        cancel,
    };
    let mut found: Vec<(usize, FileHits)> = std::thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut mine = Vec::new();
                    loop {
                        if budget.stopped() {
                            break;
                        }
                        let ix = next.fetch_add(1, Ordering::Relaxed);
                        let Some(path) = files.get(ix) else {
                            break;
                        };
                        let hits = search_file(&root.join(path), pattern, &budget);
                        if !hits.is_empty() {
                            mine.push((
                                ix,
                                FileHits {
                                    path: path.clone(),
                                    hits,
                                },
                            ));
                        }
                    }
                    mine
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_default())
            .collect()
    });
    found.sort_by_key(|(ix, _)| *ix);
    let files: Vec<FileHits> = found.into_iter().map(|(_, f)| f).collect();
    Found {
        lines: files.iter().map(|f| f.hits.len()).sum(),
        capped: budget.capped.load(Ordering::Relaxed),
        files,
    }
}

/// What a search may still list, shared by the threads, so none goes past
/// [`MAX_HITS`] or on after the search is dropped, even inside one file.
struct Budget<'a> {
    /// Lines listed so far, or tried to be.
    taken: AtomicUsize,
    /// A line was found past [`MAX_HITS`].
    capped: AtomicBool,
    cancel: &'a AtomicBool,
}

impl Budget<'_> {
    fn stopped(&self) -> bool {
        self.cancel.load(Ordering::Relaxed) || self.capped.load(Ordering::Relaxed)
    }

    /// Room for one more line: false, and capped, once there's none.
    fn take(&self) -> bool {
        if self.taken.fetch_add(1, Ordering::Relaxed) < MAX_HITS {
            return true;
        }
        self.capped.store(true, Ordering::Relaxed);
        false
    }
}

/// The lines of the file at `path` that `pattern` matches, while `budget`
/// has room. Nothing for a file that's too big, isn't text, or can't be
/// read.
fn search_file(path: &Path, pattern: &Regex, budget: &Budget) -> Vec<Hit> {
    use std::io::Read as _;
    let Ok(info) = std::fs::symlink_metadata(path) else {
        return Vec::new();
    };
    if !info.is_file() || info.len() > MAX_FILE {
        return Vec::new();
    }
    let mut bytes = Vec::with_capacity(info.len() as usize);
    let read = std::fs::File::open(path).and_then(|f| f.take(MAX_FILE).read_to_end(&mut bytes));
    if read.is_err() || bytes[..bytes.len().min(8000)].contains(&0) {
        return Vec::new();
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return Vec::new();
    };
    // The editor drops a byte-order mark, so columns are counted without.
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut hits = Vec::new();
    for (number, line) in text.split('\n').enumerate() {
        // Checked now and then: a 4 MB file has many lines.
        if number % 512 == 0 && budget.stopped() {
            break;
        }
        let line = line.strip_suffix('\r').unwrap_or(line);
        let ranges: Vec<Range<usize>> = pattern
            .find_iter(line)
            .map(|m| m.range())
            .filter(|r| !r.is_empty())
            .collect();
        let Some(first) = ranges.first().cloned() else {
            continue;
        };
        if !budget.take() {
            break;
        }
        let (shown, ranges) = shown(line, &ranges);
        hits.push(Hit {
            line: number,
            shown: shown.into(),
            ranges,
            at: first,
        });
    }
    hits
}

/// `line` as listed, with `ranges` moved to match: leading spaces dropped,
/// and a long line cut to [`SHOWN_CHARS`] from a little before its first
/// match, with "…" where it's cut.
fn shown(line: &str, ranges: &[Range<usize>]) -> (String, Vec<Range<usize>>) {
    let first = ranges.first().map_or(0, |r| r.start);
    // Leading spaces are dropped, unless the match is in them.
    let indent = (line.len() - line.trim_start().len()).min(first);
    // A little of what comes before the match, so it's in view in a narrow
    // sidebar: [`BEFORE`] characters, from the start of a word if one
    // starts there.
    let mut start = line[indent..first]
        .char_indices()
        .rev()
        .nth(BEFORE - 1)
        .map_or(indent, |(ix, _)| indent + ix);
    if start > indent
        && let Some(space) = line[start..first].find(' ')
    {
        start += space + 1;
    }
    let mut end = line.len();
    if let Some((ix, _)) = line[start..].char_indices().nth(SHOWN_CHARS) {
        end = start + ix;
    }
    let lead = if start > indent { "…" } else { "" };
    let tail = if end < line.len() { "…" } else { "" };
    let text = format!("{lead}{}{tail}", &line[start..end]);
    let moved = ranges
        .iter()
        .filter(|r| r.start >= start && r.start < end)
        .map(|r| {
            let from = r.start - start + lead.len();
            let to = r.end.min(end) - start + lead.len();
            from..to
        })
        .collect();
    (text, moved)
}

pub enum FindEvent {
    /// Open a match: the file, in the worktree, its line, and the match's
    /// bytes in that line.
    Open {
        path: PathBuf,
        line: usize,
        at: Range<usize>,
    },
}

/// A row of the list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Row {
    File(usize),
    Hit(usize, usize),
}

/// The Search panel of one worktree.
pub struct FindPanel {
    worktree: PathBuf,
    input: Entity<TextInput>,
    include: Entity<TextInput>,
    exclude: Entity<TextInput>,
    /// The include and exclude fields are shown.
    details: bool,
    query: Query,
    found: Option<Found>,
    error: Option<SharedString>,
    searching: bool,
    /// The search under way and its stop flag.
    task: Option<(Task<()>, Arc<AtomicBool>)>,
    collapsed: HashSet<usize>,
    rows: Vec<Row>,
    scroll: UniformListScrollHandle,
    _events: [Subscription; 3],
}

impl EventEmitter<FindEvent> for FindPanel {}

impl Focusable for FindPanel {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.focus_handle(cx)
    }
}

impl FindPanel {
    pub fn new(worktree: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = cx.new(|cx| TextInput::new("Search", cx));
        let include = cx.new(|cx| TextInput::new("Files to include, e.g. src, *.ts", cx));
        let exclude = cx.new(|cx| TextInput::new("Files to exclude, e.g. *.test.ts", cx));
        let mut search_on = |field: &Entity<TextInput>| {
            cx.subscribe_in(field, window, |this, _, event, _, cx| match event {
                TextInputEvent::Changed => this.search_soon(DEBOUNCE, cx),
                TextInputEvent::Submit => this.search_soon(Duration::ZERO, cx),
                TextInputEvent::Cancel => {}
            })
        };
        let events = [search_on(&input), search_on(&include), search_on(&exclude)];
        Self {
            worktree,
            input,
            include,
            exclude,
            details: false,
            query: Query::default(),
            found: None,
            error: None,
            searching: false,
            task: None,
            collapsed: HashSet::new(),
            rows: Vec::new(),
            scroll: UniformListScrollHandle::new(),
            _events: events,
        }
    }

    /// Gives the field the keyboard, with what's in it selected.
    pub fn focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| {
            let len = input.text().len();
            input.select(0..len, cx);
        });
        window.focus(&self.input.focus_handle(cx), cx);
    }

    /// Searches again for what's there, as the files may have changed.
    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        self.search_soon(Duration::ZERO, cx);
    }

    /// Types into the include and exclude fields, and searches at once.
    #[cfg(test)]
    pub fn set_files(&mut self, include: &str, exclude: &str, cx: &mut Context<Self>) {
        self.include
            .update(cx, |input, cx| input.set_text(include, cx));
        self.exclude
            .update(cx, |input, cx| input.set_text(exclude, cx));
        self.search_soon(Duration::ZERO, cx);
    }

    /// Types `text` into the field and searches for it at once.
    #[cfg(test)]
    pub fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_text(text, cx));
        self.search_soon(Duration::ZERO, cx);
    }

    #[cfg(test)]
    pub fn found(&self) -> Option<&Found> {
        self.found.as_ref()
    }

    #[cfg(test)]
    pub fn is_searching(&self) -> bool {
        self.searching
    }

    #[cfg(test)]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    #[cfg(test)]
    pub fn set_options(
        &mut self,
        match_case: bool,
        whole_word: bool,
        regex: bool,
        cx: &mut Context<Self>,
    ) {
        self.query.match_case = match_case;
        self.query.whole_word = whole_word;
        self.query.regex = regex;
        self.search_soon(Duration::ZERO, cx);
    }

    /// Opens the `n`th matching line, counting across files.
    #[cfg(test)]
    pub fn open_nth(&mut self, n: usize, cx: &mut Context<Self>) {
        let hits = self.rows.iter().filter(|r| matches!(r, Row::Hit(..)));
        if let Some(Row::Hit(file, hit)) = hits.copied().nth(n) {
            self.open(file, hit, cx);
        }
    }

    fn toggle(&mut self, option: fn(&mut Query) -> &mut bool, cx: &mut Context<Self>) {
        let value = option(&mut self.query);
        *value = !*value;
        self.search_soon(Duration::ZERO, cx);
        cx.notify();
    }

    /// Starts a search for what's typed after `wait`, stopping any under
    /// way.
    fn search_soon(&mut self, wait: Duration, cx: &mut Context<Self>) {
        if let Some((_, cancel)) = self.task.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.query.text = self.input.read(cx).text().to_string();
        let query = self.query.clone();
        if query.text.is_empty() {
            self.found = None;
            self.error = None;
            self.searching = false;
            self.rows.clear();
            cx.notify();
            return;
        }
        let include = self.include.read(cx).text().to_string();
        let exclude = self.exclude.read(cx).text().to_string();
        self.searching = true;
        let cancel = Arc::new(AtomicBool::new(false));
        let worktree = self.worktree.clone();
        let stop = cancel.clone();
        let task = cx.spawn(async move |this, cx| {
            if !wait.is_zero() {
                cx.background_executor().timer(wait).await;
            }
            if stop.load(Ordering::Relaxed) {
                return;
            }
            // Compiled after the pause in typing, and in the background: a
            // pattern such as `\w{100}{100}` takes tens of milliseconds.
            // An error shown stays until the text is a pattern again, so it
            // doesn't blink while it's being fixed.
            let compiled = cx
                .background_spawn(async move {
                    Ok::<_, String>((query.pattern()?, Filter::new(&include, &exclude)?))
                })
                .await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let (pattern, filter) = match compiled {
                Ok(compiled) => compiled,
                Err(error) => {
                    let _ = this.update(cx, |this, cx| {
                        this.error = Some(error.into());
                        this.searching = false;
                        this.task = None;
                        cx.notify();
                    });
                    return;
                }
            };
            let _ = this.update(cx, |this, cx| {
                this.error = None;
                cx.notify();
            });
            let result = cx
                .background_spawn({
                    let stop = stop.clone();
                    async move {
                        let mut files = crate::git::files(&worktree)?;
                        files.retain(|file| filter.keeps(file));
                        Ok::<_, anyhow::Error>(search(&worktree, &files, &pattern, &stop))
                    }
                })
                .await;
            if stop.load(Ordering::Relaxed) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.searching = false;
                this.task = None;
                match result {
                    Ok(found) => {
                        this.collapsed.clear();
                        this.found = Some(found);
                        this.scroll.scroll_to_item(0, gpui::ScrollStrategy::Top);
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                this.rebuild_rows();
                cx.notify();
            });
        });
        self.task = Some((task, cancel));
        cx.notify();
    }

    fn rebuild_rows(&mut self) {
        self.rows.clear();
        let Some(found) = &self.found else {
            return;
        };
        for (f, file) in found.files.iter().enumerate() {
            self.rows.push(Row::File(f));
            if !self.collapsed.contains(&f) {
                self.rows
                    .extend((0..file.hits.len()).map(|h| Row::Hit(f, h)));
            }
        }
    }

    fn open(&mut self, file: usize, hit: usize, cx: &mut Context<Self>) {
        let Some(found) = &self.found else {
            return;
        };
        let (Some(file), Some(hit)) = (
            found.files.get(file),
            found.files.get(file).and_then(|f| f.hits.get(hit)),
        ) else {
            return;
        };
        cx.emit(FindEvent::Open {
            path: file.path.clone(),
            line: hit.line,
            at: hit.at.clone(),
        });
    }

    fn summary(&self) -> Option<(SharedString, bool)> {
        if let Some(error) = &self.error {
            return Some((error.clone(), true));
        }
        if self.searching && self.found.is_none() {
            return Some(("Searching…".into(), false));
        }
        let found = self.found.as_ref()?;
        let text = match (found.lines, found.files.len()) {
            (0, _) => "No results.".to_string(),
            (lines, files) => {
                let lines_word = if lines == 1 { "line" } else { "lines" };
                let files_word = if files == 1 { "file" } else { "files" };
                if found.capped {
                    format!(
                        "The first {lines} {lines_word}, in {files} {files_word}. Type more to narrow it down."
                    )
                } else {
                    format!("{lines} {lines_word} in {files} {files_word}")
                }
            }
        };
        Some((text.into(), false))
    }

    fn render_rows(&mut self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(found) = &self.found else {
            return Vec::new();
        };
        range
            .filter_map(|ix| {
                let row = *self.rows.get(ix)?;
                Some(match row {
                    Row::File(f) => {
                        let file = &found.files[f];
                        let collapsed = self.collapsed.contains(&f);
                        let name = file
                            .path
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        let folder = file
                            .path
                            .parent()
                            .map(|p| p.to_string_lossy().into_owned())
                            .unwrap_or_default();
                        div()
                            .id(("find-file", ix))
                            .h(px(ROW))
                            .w_full()
                            .px_2()
                            .flex()
                            .items_center()
                            .gap_1p5()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .child(
                                if collapsed {
                                    Icon::ChevronRight
                                } else {
                                    Icon::ChevronDown
                                }
                                .sized(px(12.), theme::faint()),
                            )
                            .child(file_icons::file_icon(&file.path))
                            .child(
                                div()
                                    .flex_none()
                                    .max_w(gpui::relative(0.6))
                                    .truncate()
                                    .child(name),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme::faint())
                                    .child(folder),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .px_1p5()
                                    .rounded_full()
                                    .bg(theme::hover())
                                    .text_xs()
                                    .text_color(theme::muted())
                                    .child(file.hits.len().to_string()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !this.collapsed.remove(&f) {
                                    this.collapsed.insert(f);
                                }
                                this.rebuild_rows();
                                cx.notify();
                            }))
                            .into_any_element()
                    }
                    Row::Hit(f, h) => {
                        let hit = &found.files[f].hits[h];
                        let highlights = hit.ranges.iter().map(|r| {
                            (
                                r.clone(),
                                HighlightStyle {
                                    background_color: Some(theme::terminal_find_match()),
                                    color: Some(theme::text()),
                                    ..Default::default()
                                },
                            )
                        });
                        div()
                            .id(("find-hit", ix))
                            .h(px(ROW))
                            .w_full()
                            .pl(px(30.))
                            .pr_2()
                            .flex()
                            .items_center()
                            .gap_2()
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(theme::muted())
                                    .child(
                                        StyledText::new(hit.shown.clone())
                                            .with_highlights(highlights),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(theme::faint())
                                    .child((hit.line + 1).to_string()),
                            )
                            .on_click(cx.listener(move |this, _, _, cx| this.open(f, h, cx)))
                            .into_any_element()
                    }
                })
            })
            .collect()
    }
}

impl FindPanel {
    /// The "⋯" that shows the include and exclude fields, and them.
    fn render_details(&self, cx: &mut Context<Self>) -> impl IntoElement {
        // Shown while they hold something, even when folded away.
        let filtering =
            !self.include.read(cx).text().is_empty() || !self.exclude.read(cx).text().is_empty();
        let color = if filtering {
            theme::text()
        } else {
            theme::faint()
        };
        let label = |text: &'static str| div().text_xs().text_color(theme::faint()).child(text);
        div()
            .flex_none()
            .px_2()
            .pb_2()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div().flex().justify_end().child(
                    div()
                        .id("find-details")
                        .px_1()
                        .rounded_md()
                        .cursor_pointer()
                        .hover(|s| s.bg(theme::hover()))
                        .child(Icon::EllipsisVertical.view(color).with_transformation(
                            gpui::Transformation::rotate(gpui::radians(
                                std::f32::consts::FRAC_PI_2,
                            )),
                        ))
                        .tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new("Files to Include and Exclude")
                                .build(window, cx)
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.details = !this.details;
                            cx.notify();
                        })),
                ),
            )
            .when(self.details || filtering, |el| {
                el.child(label("files to include"))
                    .child(self.include.clone())
                    .child(label("files to exclude"))
                    .child(self.exclude.clone())
            })
    }
}

impl Drop for FindPanel {
    fn drop(&mut self) {
        if let Some((_, cancel)) = self.task.take() {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

impl Render for FindPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let toggle = |id: &'static str,
                      icon: Icon,
                      tip: &'static str,
                      on: bool,
                      option: fn(&mut Query) -> &mut bool| {
            let color = if on { theme::text() } else { theme::faint() };
            div()
                .id(id)
                .flex_none()
                .p_1()
                .rounded_md()
                .cursor_pointer()
                .when(on, |el| el.bg(theme::selected()))
                .hover(|s| s.bg(theme::hover()))
                .child(icon.view(color))
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
                })
                .on_click(cx.listener(move |this, _, _, cx| this.toggle(option, cx)))
        };
        let rows = self.rows.len();
        div()
            .size_full()
            .flex()
            .flex_col()
            .text_sm()
            .child(
                div()
                    .flex_none()
                    .px_2()
                    .pb_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(div().flex_1().min_w_0().child(self.input.clone()))
                    .child(toggle(
                        "match-case",
                        Icon::CaseSensitive,
                        "Match Case",
                        self.query.match_case,
                        |q| &mut q.match_case,
                    ))
                    .child(toggle(
                        "whole-word",
                        Icon::WholeWord,
                        "Match Whole Word",
                        self.query.whole_word,
                        |q| &mut q.whole_word,
                    ))
                    .child(toggle(
                        "use-regex",
                        Icon::Asterisk,
                        "Use Regular Expression",
                        self.query.regex,
                        |q| &mut q.regex,
                    )),
            )
            .child(self.render_details(cx))
            .children(self.summary().map(|(text, error)| {
                div()
                    .flex_none()
                    .px_3()
                    .pb_1()
                    .text_xs()
                    .text_color(if error { theme::red() } else { theme::faint() })
                    .child(text)
            }))
            .child(
                uniform_list(
                    "find-results",
                    rows,
                    cx.processor(|this, range: Range<usize>, _window, cx| {
                        this.render_rows(range, cx)
                    }),
                )
                .track_scroll(&self.scroll)
                .flex_1(),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(text: &str) -> Query {
        Query {
            text: text.into(),
            ..Query::default()
        }
    }

    #[test]
    fn options_change_what_matches() {
        let line = "let fooBar = foo_bar(foo);";
        let count = |q: Query| q.pattern().unwrap().find_iter(line).count();
        assert_eq!(count(query("foo")), 3, "either case, anywhere");
        assert_eq!(count(query("FOO")), 3);
        assert_eq!(
            count(Query {
                match_case: true,
                ..query("FOO")
            }),
            0
        );
        assert_eq!(
            count(Query {
                whole_word: true,
                ..query("foo")
            }),
            1
        );
        // Text is matched as typed; a pattern only when asked.
        assert_eq!(count(query("foo_bar(")), 1);
        assert_eq!(
            count(Query {
                regex: true,
                ..query(r"foo\w+")
            }),
            2
        );
        let bad = Query {
            regex: true,
            ..query("foo(")
        };
        assert!(bad.pattern().unwrap_err().starts_with("Not a pattern"));
    }

    #[test]
    fn whole_word_does_not_mend_a_broken_pattern() {
        let broken = Query {
            regex: true,
            whole_word: true,
            ..query("a)|(b")
        };
        let error = broken.pattern().unwrap_err();
        assert!(error.starts_with("Not a pattern"), "{error}");
        // A good one is still wrapped.
        let good = Query {
            regex: true,
            whole_word: true,
            ..query("a|b")
        };
        assert_eq!(good.pattern().unwrap().find_iter("a ab b").count(), 2);
    }

    #[test]
    fn include_and_exclude_as_in_vs_code() {
        let keeps = |include: &str, exclude: &str, path: &str| {
            Filter::new(include, exclude)
                .unwrap()
                .keeps(Path::new(path))
        };
        // Nothing typed: everything.
        assert!(keeps("", "", "src/a.rs"));
        // A name or a glob matches at any depth, a folder all inside it.
        assert!(keeps("*.rs", "", "src/deep/a.rs"));
        assert!(!keeps("*.rs", "", "src/a.ts"));
        assert!(keeps("src", "", "src/deep/a.ts"));
        assert!(keeps("components", "", "web/components/a.tsx"));
        assert!(!keeps("src", "", "lib/a.rs"));
        // `*` stays within a folder; `**` crosses them.
        assert!(!keeps("./src/*.rs", "", "src/deep/a.rs"));
        assert!(keeps("./src/**/*.rs", "", "src/deep/a.rs"));
        // From the top only, with ./ or /.
        assert!(!keeps("./src", "", "web/src/a.rs"));
        assert!(keeps("/src", "", "src/a.rs"));
        // Several, by commas, but not the ones in braces.
        assert!(keeps("*.md, *.{ts,tsx}", "", "a/b.tsx"));
        assert!(keeps("*.md, *.{ts,tsx}", "", "README.md"));
        assert!(!keeps("*.md, *.{ts,tsx}", "", "a.rs"));
        // Exclude wins.
        assert!(!keeps("src", "*.test.ts, fixtures/", "src/a.test.ts"));
        assert!(!keeps("", "fixtures/", "src/fixtures/big.json"));
        assert!(keeps("src", "*.test.ts", "src/a.ts"));
        // Commas that are part of a glob: in a class, or escaped.
        assert!(keeps("[a,b].rs", "", "x/b.rs"));
        assert!(!keeps("[a,b].rs", "", "x/c.rs"));
        assert!(keeps("[],x].rs, *.md", "", ",.rs"));
        assert!(keeps("[],x].rs, *.md", "", "a.md"));
        if cfg!(not(windows)) {
            assert!(keeps(r"report\,final.md", "", "docs/report,final.md"));
            assert!(!keeps(r"report\,final.md", "", "final.md"));
        }
        // A backslash in a class is a character, not an escape.
        if cfg!(not(windows)) {
            assert!(keeps(r"[\].rs, *.md", "", "README.md"));
            assert!(keeps(r"[\].rs, *.md", "", "a/\\.rs"));
            assert!(!keeps(r"[\].rs, *.md", "", "a/].rs"));
        }
        // Only a class's first character negates it.
        assert!(keeps("[!^].rs, *.md", "", "src/a.rs"));
        assert!(keeps("[!^].rs, *.md", "", "README.md"));
        assert!(!keeps("[!^].rs, *.md", "", "src/^.rs"));
        assert!(keeps("[!]].rs, *.md", "", "a.md"));
        // The worktree itself: everything.
        for root in ["./", "/", ".", "./, *.md"] {
            assert!(keeps(root, "", "src/deep/a.rs"), "{root}");
            assert!(keeps(root, "", "a.rs"), "{root}");
            assert!(!keeps("", root, "a.rs"), "{root}");
        }
        // Stars joined to a name still match at any depth.
        assert!(keeps("**foo.rs", "", "nested/foo.rs"));
        assert!(keeps("**foo.rs", "", "barfoo.rs"));
        // A trailing slash: a folder, not a file of that name.
        assert!(keeps("", "fixtures/", "fixtures"));
        assert!(!keeps("", "fixtures/", "a/fixtures/x.json"));
        assert!(!keeps("", "fixtures", "fixtures"));
        let bad = Filter::new("src/[", "").unwrap_err();
        assert!(bad.starts_with("Files to include: not a pattern"), "{bad}");
    }

    #[test]
    fn long_lines_are_cut_around_the_match() {
        let (text, ranges) = shown("    let x = 1;", std::slice::from_ref(&(8..9)));
        assert_eq!(text, "let x = 1;");
        assert_eq!(&text[ranges[0].clone()], "x");
        let line = format!("{}needle{}", "a".repeat(500), "b".repeat(500));
        let (text, ranges) = shown(&line, std::slice::from_ref(&(500..506)));
        assert!(text.starts_with('…') && text.ends_with('…'));
        assert_eq!(&text[ranges[0].clone()], "needle");
        assert!(text.chars().count() <= SHOWN_CHARS + 2);
        // Close before the match, from a word's start.
        let line = "Run **every** test with `npm test`, and read the *sync* notes.";
        let at = line.find("sync").unwrap();
        let (text, ranges) = shown(line, std::slice::from_ref(&(at..at + 4)));
        assert_eq!(text, "…and read the *sync* notes.");
        assert_eq!(&text[ranges[0].clone()], "sync");
    }

    #[test]
    fn searches_files_skipping_binary_big_and_unlisted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/a.rs"),
            "fn main() {\r\n    needle();\r\n}\r\n",
        )
        .unwrap();
        std::fs::write(root.join("b.txt"), "\u{feff}needle needle\nnothing\n").unwrap();
        std::fs::write(root.join("bin"), b"needle\0binary").unwrap();
        std::fs::write(root.join("unlisted.txt"), "needle\n").unwrap();
        let files = vec![
            PathBuf::from("b.txt"),
            PathBuf::from("bin"),
            PathBuf::from("src/a.rs"),
        ];
        let pattern = query("needle").pattern().unwrap();
        let found = search(root, &files, &pattern, &AtomicBool::new(false));
        assert_eq!(found.lines, 2);
        assert!(!found.capped);
        let names: Vec<_> = found.files.iter().map(|f| f.path.clone()).collect();
        assert_eq!(names, [PathBuf::from("b.txt"), PathBuf::from("src/a.rs")]);
        let b = &found.files[0].hits[0];
        assert_eq!(
            (b.line, b.at.clone(), b.ranges.len()),
            (0, 0..6, 2),
            "the mark isn't counted"
        );
        let a = &found.files[1].hits[0];
        assert_eq!((a.line, a.at.clone()), (1, 4..10));
        assert_eq!(a.shown.as_ref(), "needle();", "no indent, no \\r");
    }

    #[test]
    fn stops_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let text = "x\n".repeat(MAX_HITS / 2 + 10);
        let files: Vec<PathBuf> = (0..3).map(|n| PathBuf::from(format!("{n}.txt"))).collect();
        for file in &files {
            std::fs::write(dir.path().join(file), &text).unwrap();
        }
        let found = search(
            dir.path(),
            &files,
            &query("x").pattern().unwrap(),
            &AtomicBool::new(false),
        );
        assert!(found.capped);
        assert_eq!(found.lines, MAX_HITS);
    }

    /// One file with more matching lines than the cap stops at it, rather
    /// than listing them all and dropping the rest after.
    #[test]
    fn one_big_file_stops_at_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("log.txt");
        std::fs::write(&file, "x\n".repeat(10_000)).unwrap();
        let cancel = AtomicBool::new(false);
        let budget = Budget {
            taken: AtomicUsize::new(0),
            capped: AtomicBool::new(false),
            cancel: &cancel,
        };
        let hits = search_file(&file, &query("x").pattern().unwrap(), &budget);
        assert_eq!(hits.len(), MAX_HITS);
        assert!(budget.capped.load(Ordering::Relaxed));
        // Stopped, it reads no further.
        cancel.store(true, Ordering::Relaxed);
        let budget = Budget {
            taken: AtomicUsize::new(0),
            capped: AtomicBool::new(false),
            cancel: &cancel,
        };
        assert!(search_file(&file, &query("x").pattern().unwrap(), &budget).is_empty());
    }

    /// A match in a line's indent: the indent is kept, so it shows.
    #[test]
    fn a_match_in_the_indent() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.txt"), "  indented\nnot\n").unwrap();
        let pattern = Query {
            regex: true,
            ..query(r"^\s+")
        }
        .pattern()
        .unwrap();
        let found = search(
            dir.path(),
            &[PathBuf::from("a.txt")],
            &pattern,
            &AtomicBool::new(false),
        );
        assert_eq!(found.lines, 1);
        let hit = &found.files[0].hits[0];
        assert_eq!(hit.shown.as_ref(), "  indented");
        assert_eq!(hit.ranges, vec![(0..2)]);
        assert_eq!(hit.at, 0..2);
    }
}
