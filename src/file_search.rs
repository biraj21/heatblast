//! Go to File (Cmd-P): type part of a name and open the file, as in VS Code
//! and Zed, among the selected worktree's files.
//!
//! The files are Git's list (tracked and new, not ignored), read in the
//! background and kept while the worktree is selected. Matching runs
//! in the background too, with Helix's matcher (`nucleo-matcher`), which
//! scores letters that start a word or follow a `/` higher, so `fs` finds
//! `file_search.rs` before `offset.rs`. A newer search replaces an older one
//! still running, so typing never waits on it. The last results stay on
//! screen, with the list they came from, until newer ones are ready, so the
//! list never blinks while typing or when the files are read again.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{MAIN_SEPARATOR, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    AnyElement, App, Context, Entity, EventEmitter, FocusHandle, Focusable, HighlightStyle,
    KeyBinding, ScrollStrategy, SharedString, StyledText, Subscription, Task,
    UniformListScrollHandle, Window, actions, div, px, uniform_list,
};
use nucleo_matcher::pattern::{CaseMatching, Normalization, Pattern};
use nucleo_matcher::{Config, Matcher, Utf32Str, Utf32String};
use unicode_segmentation::UnicodeSegmentation as _;

use crate::file_icons;
use crate::icons::Icon;
use crate::text_input::{TextInput, TextInputEvent};
use crate::theme;

actions!(file_search, [SelectNext, SelectPrevious]);

const CONTEXT: &str = "FileSearch";

/// The most results listed. Past these, typing more narrows them down.
pub const MAX_RESULTS: usize = 200;
/// Rows shown before the list scrolls.
const VISIBLE_ROWS: usize = 12;
const ROW: f32 = 28.;

pub fn key_bindings() -> Vec<KeyBinding> {
    let ctx = Some(CONTEXT);
    let mut bindings = vec![
        KeyBinding::new("down", SelectNext, ctx),
        KeyBinding::new("up", SelectPrevious, ctx),
    ];
    // As in VS Code's picker. Elsewhere Ctrl-P opens it.
    if cfg!(target_os = "macos") {
        bindings.extend([
            KeyBinding::new("ctrl-n", SelectNext, ctx),
            KeyBinding::new("ctrl-p", SelectPrevious, ctx),
        ]);
    }
    bindings
}

/// A worktree's files, ready to match.
pub struct FileList {
    paths: Vec<PathBuf>,
    /// Only paths that can't be matched directly from their original bytes.
    texts: Vec<Option<Utf32String>>,
}

impl FileList {
    pub fn new(paths: Vec<PathBuf>) -> Self {
        let texts = paths
            .iter()
            .map(|path| {
                (!path.as_os_str().as_encoded_bytes().is_ascii() || path.is_absolute())
                    .then(|| Utf32String::from(crate::paths::display(path)))
            })
            .collect();
        Self { paths, texts }
    }

    fn text(&self, ix: usize) -> Utf32Str<'_> {
        match &self.texts[ix] {
            Some(text) => text.slice(..),
            None => Utf32Str::Ascii(self.paths[ix].as_os_str().as_encoded_bytes()),
        }
    }
}

/// A file that matches, and which letters of its path matched.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Found {
    ix: usize,
    /// Indices into the path's grapheme clusters, as the matcher counts.
    letters: Vec<u32>,
}

/// The files matching `query`, best first, at most [`MAX_RESULTS`]. With no
/// query, the files the worktree changed come first, then the rest by path.
fn search(
    files: &FileList,
    query: &str,
    changed: &HashSet<PathBuf>,
    cancelled: &AtomicBool,
) -> Vec<Found> {
    let found = |ix| Found {
        ix,
        letters: Vec::new(),
    };
    if query.trim().is_empty() {
        return [true, false]
            .into_iter()
            .flat_map(|include_changed| {
                files
                    .paths
                    .iter()
                    .enumerate()
                    .take_while(|_| !cancelled.load(Ordering::Relaxed))
                    .filter(move |(_, path)| changed.contains(*path) == include_changed)
                    .map(|(ix, _)| found(ix))
            })
            .take(MAX_RESULTS)
            .collect();
    }
    let pattern = Pattern::parse(query, CaseMatching::Smart, Normalization::Smart);
    let mut matcher = Matcher::new(Config::DEFAULT.match_paths());
    let mut scored: Vec<(u32, usize)> = (0..files.paths.len())
        .take_while(|_| !cancelled.load(Ordering::Relaxed))
        .filter_map(|ix| Some((pattern.score(files.text(ix), &mut matcher)?, ix)))
        .collect();
    if cancelled.load(Ordering::Relaxed) {
        return Vec::new();
    }
    // Best score first; then the shorter path, then by path.
    let key = |&(score, ix): &(u32, usize)| (std::cmp::Reverse(score), files.text(ix).len(), ix);
    if scored.len() > MAX_RESULTS {
        scored.select_nth_unstable_by_key(MAX_RESULTS - 1, key);
        scored.truncate(MAX_RESULTS);
    }
    scored.sort_unstable_by_key(key);
    scored
        .into_iter()
        .map(|(_, ix)| {
            let mut letters = Vec::new();
            pattern.indices(files.text(ix), &mut matcher, &mut letters);
            letters.sort_unstable();
            letters.dedup();
            Found { ix, letters }
        })
        .collect()
}

/// The byte ranges in `text` of the grapheme clusters at `letters`, joined
/// where they touch.
fn byte_ranges(text: &str, letters: &[u32]) -> Vec<Range<usize>> {
    let mut ranges: Vec<Range<usize>> = Vec::new();
    let mut wanted = letters.iter().peekable();
    for (n, (start, grapheme)) in text.grapheme_indices(true).enumerate() {
        let Some(&&next) = wanted.peek() else {
            break;
        };
        if next as usize != n {
            continue;
        }
        wanted.next();
        let end = start + grapheme.len();
        match ranges.last_mut() {
            Some(last) if last.end == start => last.end = end,
            _ => ranges.push(start..end),
        }
    }
    ranges
}

/// `ranges` that fall in `within`, moved to start from it.
fn ranges_in(ranges: &[Range<usize>], within: Range<usize>) -> Vec<Range<usize>> {
    ranges
        .iter()
        .filter_map(|r| {
            let (start, end) = (r.start.max(within.start), r.end.min(within.end));
            (start < end).then(|| start - within.start..end - within.start)
        })
        .collect()
}

pub enum FileSearchEvent {
    /// Open this file, relative to the worktree.
    Open(PathBuf),
    Dismiss,
}

pub struct FileSearch {
    input: Entity<TextInput>,
    /// The newest list, which the next search reads. None while the list is
    /// read for the first time.
    files: Option<Arc<FileList>>,
    error: Option<SharedString>,
    changed: Arc<HashSet<PathBuf>>,
    /// What the last finished search found, shown until a newer one
    /// finishes.
    shown: Option<Results>,
    selected: usize,
    scroll: UniformListScrollHandle,
    /// The search under way; a newer one drops it.
    searching: Option<(Arc<AtomicBool>, Task<()>)>,
    /// Enter was pressed before the search for what's typed finished: its
    /// best match opens when it does.
    open_when_found: bool,
    _input: Subscription,
}

/// Matches, with the list their indexes point into, so replacing the list
/// can't make a row show or open a different file.
struct Results {
    files: Arc<FileList>,
    found: Vec<Found>,
}

impl Results {
    fn path(&self, ix: usize) -> Option<&PathBuf> {
        self.files.paths.get(self.found.get(ix)?.ix)
    }
}

impl EventEmitter<FileSearchEvent> for FileSearch {}

impl Focusable for FileSearch {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.input.read(cx).focus_handle(cx)
    }
}

impl FileSearch {
    /// `changed` are the files the worktree changed, listed first before
    /// anything is typed.
    pub fn new(
        files: Option<Arc<FileList>>,
        changed: HashSet<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let input = cx.new(|cx| TextInput::new("Search files by name", cx));
        let subscription = cx.subscribe_in(&input, window, |this, _, event, _, cx| match event {
            TextInputEvent::Changed => {
                // Enter meant what was typed then.
                this.open_when_found = false;
                this.search(true, cx);
            }
            TextInputEvent::Submit if this.searching.is_some() => this.open_when_found = true,
            TextInputEvent::Submit => this.open(this.selected, cx),
            TextInputEvent::Cancel => cx.emit(FileSearchEvent::Dismiss),
        });
        let mut this = Self {
            input,
            files,
            error: None,
            changed: Arc::new(changed),
            shown: None,
            selected: 0,
            scroll: UniformListScrollHandle::new(),
            searching: None,
            open_when_found: false,
            _input: subscription,
        };
        this.search(false, cx);
        this
    }

    /// A newer list of the files: searched again for what's typed. The
    /// results from the old list stay until the new ones are ready.
    pub fn set_files(&mut self, files: Arc<FileList>, cx: &mut Context<Self>) {
        self.files = Some(files);
        self.error = None;
        self.search(false, cx);
    }

    pub fn set_error(&mut self, error: SharedString, cx: &mut Context<Self>) {
        self.error = Some(error);
        cx.notify();
    }

    /// For the screenshots, which are macOS's alone.
    #[cfg(all(test, target_os = "macos"))]
    pub fn type_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.input.update(cx, |input, cx| input.set_text(text, cx));
        self.search(false, cx);
    }

    /// The files listed on screen.
    #[cfg(test)]
    pub fn results(&self) -> Vec<PathBuf> {
        let Some(shown) = &self.shown else {
            return Vec::new();
        };
        (0..shown.found.len())
            .filter_map(|ix| shown.path(ix).cloned())
            .collect()
    }

    fn cancel_search(&mut self) {
        if let Some((cancelled, _)) = self.searching.take() {
            cancelled.store(true, Ordering::Relaxed);
        }
    }

    fn search(&mut self, debounce: bool, cx: &mut Context<Self>) {
        self.cancel_search();
        cx.notify();
        let Some(files) = self.files.clone() else {
            return;
        };
        let list = files.clone();
        let query = self.input.read(cx).text().to_string();
        let changed = self.changed.clone();
        let cancelled = Arc::new(AtomicBool::new(false));
        let running = cancelled.clone();
        let task = cx.spawn(async move |this, cx| {
            if debounce {
                cx.background_executor()
                    .timer(Duration::from_millis(45))
                    .await;
            }
            let found = cx
                .background_spawn(async move { search(&files, &query, &changed, &running) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.shown = Some(Results { files: list, found });
                this.selected = 0;
                this.scroll.scroll_to_item(0, ScrollStrategy::Top);
                this.searching = None;
                if std::mem::take(&mut this.open_when_found) {
                    this.open(0, cx);
                }
                cx.notify();
            });
        });
        self.searching = Some((cancelled, task));
    }

    fn open(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(path) = self.shown.as_ref().and_then(|shown| shown.path(ix)) {
            cx.emit(FileSearchEvent::Open(path.clone()));
        }
    }

    fn found_count(&self) -> usize {
        self.shown.as_ref().map_or(0, |shown| shown.found.len())
    }

    fn step(&mut self, by: isize, cx: &mut Context<Self>) {
        let len = self.found_count();
        if len == 0 {
            return;
        }
        self.selected = (self.selected as isize + by).rem_euclid(len as isize) as usize;
        self.scroll
            .scroll_to_item(self.selected, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn render_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(shown) = &self.shown else {
            return Vec::new();
        };
        let matched = HighlightStyle {
            color: Some(theme::accent()),
            font_weight: Some(gpui::FontWeight::SEMIBOLD),
            ..Default::default()
        };
        range
            .filter_map(|ix| {
                let found = shown.found.get(ix)?;
                let path = shown.files.paths.get(found.ix)?;
                let picked = path.clone();
                let text = crate::paths::display(path);
                let highlights = byte_ranges(&text, &found.letters);
                // The name, then its folder in smaller grey, as VS Code
                // lists them.
                let name_start = text.rfind(MAIN_SEPARATOR).map_or(0, |i| i + 1);
                let name = &text[name_start..];
                let folder = &text[..name_start.saturating_sub(1)];
                let styled = |part: &str, within: Range<usize>| {
                    StyledText::new(part.to_string()).with_highlights(
                        ranges_in(&highlights, within)
                            .into_iter()
                            .map(|range| (range, matched)),
                    )
                };
                Some(
                    div()
                        .id(("found", ix))
                        .h(px(ROW))
                        // The whole width, so the picked row reads as one.
                        .w_full()
                        .overflow_hidden()
                        .px_3()
                        .flex()
                        .items_center()
                        .gap_2()
                        .rounded_md()
                        .cursor_pointer()
                        .when(ix == self.selected, |el| el.bg(theme::selected()))
                        .when(ix != self.selected, |el| el.hover(|s| s.bg(theme::hover())))
                        .child(file_icons::file_icon(path))
                        .child(
                            div()
                                .flex_none()
                                .max_w(gpui::relative(0.7))
                                .truncate()
                                .child(styled(name, name_start..text.len())),
                        )
                        .when(!folder.is_empty(), |el| {
                            el.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_xs()
                                    .text_color(theme::faint())
                                    .child(styled(folder, 0..folder.len())),
                            )
                        })
                        // The file the row showed, whatever has replaced it.
                        .on_click(cx.listener(move |_, _, _, cx| {
                            cx.emit(FileSearchEvent::Open(picked.clone()));
                        }))
                        .into_any_element(),
                )
            })
            .collect()
    }
}

impl Drop for FileSearch {
    fn drop(&mut self) {
        self.cancel_search();
    }
}

impl Render for FileSearch {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let hint = |text: SharedString| {
            div()
                .px_4()
                .py_3()
                .text_sm()
                .text_color(theme::faint())
                .child(text)
        };
        let rows = self.found_count();
        let body = match (&self.files, &self.error) {
            (_, Some(error)) => hint(error.clone())
                .text_color(theme::red())
                .into_any_element(),
            (None, None) => hint("Reading the worktree's files…".into()).into_any_element(),
            (Some(_), None) if rows == 0 && self.searching.is_some() => {
                hint("Searching…".into()).into_any_element()
            }
            (Some(_), None) if rows == 0 => hint("No file matches.".into()).into_any_element(),
            (Some(_), None) => uniform_list(
                "found-files",
                rows,
                cx.processor(|this, range: Range<usize>, _window, cx| this.render_rows(range, cx)),
            )
            .track_scroll(&self.scroll)
            .h(px(ROW * rows.min(VISIBLE_ROWS) as f32))
            .px_1()
            .into_any_element(),
        };
        div()
            .key_context(CONTEXT)
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(1, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(-1, cx)))
            .w(px(600.))
            .flex()
            .flex_col()
            .text_sm()
            .rounded_lg()
            .bg(theme::sidebar_bg())
            .border_1()
            .border_color(theme::border())
            .shadow_lg()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme::border())
                    .child(Icon::Search.sized(px(14.), theme::faint()))
                    .child(div().flex_1().child(self.input.clone())),
            )
            .child(div().py_1().child(body))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search(files: &FileList, query: &str, changed: &HashSet<PathBuf>) -> Vec<Found> {
        super::search(files, query, changed, &AtomicBool::new(false))
    }

    fn list(paths: &[&str]) -> FileList {
        FileList::new(paths.iter().map(PathBuf::from).collect())
    }

    fn names(files: &FileList, found: &[Found]) -> Vec<String> {
        found
            .iter()
            .map(|f| crate::paths::display(&files.paths[f.ix]))
            .collect()
    }

    #[test]
    fn matching_uses_the_displayed_path_even_when_its_bytes_cant_be_borrowed() {
        #[cfg(unix)]
        use std::os::unix::ffi::OsStrExt;
        let paths = vec![
            PathBuf::from("src/main.rs"),
            PathBuf::from("src/日本語.rs"),
            #[cfg(unix)]
            std::ffi::OsStr::from_bytes(b"src/\xff.rs").into(),
        ];
        let files = FileList::new(paths);
        assert!(files.texts[0].is_none());
        for (ix, path) in files.paths.iter().enumerate() {
            let expected = Utf32String::from(crate::paths::display(path));
            assert_eq!(files.text(ix), expected.slice(..));
        }
    }

    #[test]
    fn finds_files_by_scattered_letters_best_first() {
        let files = list(&[
            "src/offset.rs",
            "src/file_search.rs",
            "docs/notes.md",
            "src/main.rs",
            "src/terminal/mod.rs",
        ]);
        let none = HashSet::new();
        let found = search(&files, "fs", &none);
        assert_eq!(names(&files, &found)[0], "src/file_search.rs");
        assert_eq!(
            names(&files, &search(&files, "main", &none)),
            ["src/main.rs"]
        );
        assert_eq!(
            names(&files, &search(&files, "term mod", &none)),
            ["src/terminal/mod.rs"]
        );
        // The example in the notes.
        assert_eq!(
            names(&files, &search(&files, "tmod", &none)),
            ["src/terminal/mod.rs"]
        );
        // Capitals only matter when typed.
        assert_eq!(search(&files, "MAIN", &none).len(), 0);
        assert!(search(&files, "zzz", &none).is_empty());
    }

    #[test]
    fn nothing_typed_lists_changed_files_first() {
        let files = list(&["a.txt", "b.txt", "c.txt"]);
        let changed = HashSet::from([PathBuf::from("c.txt")]);
        assert_eq!(
            names(&files, &search(&files, "", &changed)),
            ["c.txt", "a.txt", "b.txt"]
        );
    }

    #[test]
    fn at_most_a_few_hundred_and_fast_on_a_big_repo() {
        // 100,000 paths, as in a large monorepo.
        let paths: Vec<PathBuf> = (0..100_000)
            .map(|n| {
                PathBuf::from(format!(
                    "packages/pkg{}/src/component_{n}/index.ts",
                    n % 300
                ))
            })
            .collect();
        let files = FileList::new(paths);
        let started = std::time::Instant::now();
        let found = search(&files, "comp12idx", &HashSet::new());
        let took = started.elapsed();
        eprintln!("searched {} paths in {took:?}", files.paths.len());
        assert_eq!(found.len(), MAX_RESULTS);
        // Well under a frame in a release build; this is a debug one.
        assert!(took < std::time::Duration::from_secs(2), "{took:?}");
    }

    #[test]
    fn matched_letters_are_highlighted_where_they_are() {
        let files = list(&["src/日本語/main.rs"]);
        let found = search(&files, "日main", &HashSet::new());
        let text = crate::paths::display(&files.paths[0]);
        let ranges = byte_ranges(&text, &found[0].letters);
        let picked: Vec<&str> = ranges.iter().map(|r| &text[r.clone()]).collect();
        assert_eq!(picked, ["日", "main"]);
        // Split between the folder and the name.
        let name_start = text.rfind('/').unwrap() + 1;
        let name = &text[name_start..];
        let in_name: Vec<&str> = ranges_in(&ranges, name_start..text.len())
            .into_iter()
            .map(|r| &name[r])
            .collect();
        assert_eq!(in_name, ["main"]);
    }
}
