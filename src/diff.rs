//! Collects a worktree's changes for review: everything since its branch
//! split from the base, committed or not, including new files.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Read as _;
use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use similar::{ChangeTag, TextDiff};

use anyhow::Result;

use crate::git;
use crate::highlight::{self, FileColors, Language, Spans};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    /// New and not yet added to Git.
    Untracked,
}

impl FileStatus {
    pub fn letter(self) -> &'static str {
        match self {
            FileStatus::Added => "A",
            FileStatus::Deleted => "D",
            FileStatus::Modified => "M",
            FileStatus::Renamed => "R",
            FileStatus::Untracked => "U",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Context,
    Added,
    Removed,
    /// Git's "\ No newline at end of file".
    Note,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: LineKind,
    pub old: Option<u32>,
    pub new: Option<u32>,
    pub text: String,
    /// The words that changed, in an edited line paired with its old or
    /// new version. Byte ranges in `text`.
    pub emphasis: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_path: Option<String>,
    pub status: FileStatus,
    /// The blobs before and after, as Git names them, for highlighting.
    pub old_id: Option<String>,
    pub new_id: Option<String>,
    pub binary: bool,
    /// The size of a new file too big to read.
    pub too_large: Option<u64>,
    /// Too many changed lines to show unless asked: only counted.
    pub collapsed: bool,
    /// Lines past [`Limits::shown`] in a file shown on request.
    pub hidden_lines: usize,
    pub hunks: Vec<Hunk>,
    pub additions: usize,
    pub deletions: usize,
}

impl FileDiff {
    /// A modified file with no lines, for tests that only need its path.
    #[cfg(test)]
    pub fn named(path: &str) -> Self {
        Self::new(path.to_string(), FileStatus::Modified)
    }

    fn new(path: String, status: FileStatus) -> Self {
        Self {
            path,
            old_path: None,
            status,
            old_id: None,
            new_id: None,
            binary: false,
            too_large: None,
            collapsed: false,
            hidden_lines: 0,
            hunks: Vec::new(),
            additions: 0,
            deletions: 0,
        }
    }

    fn kept_lines(&self) -> usize {
        self.hunks.iter().map(|h| h.lines.len()).sum()
    }
}

/// How much of a diff is kept in memory and drawn. A lockfile rewrite or a
/// generated file can change hundreds of thousands of lines; nobody reads
/// those line by line, and keeping them would cost hundreds of megabytes.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Files with more changed lines than this start collapsed.
    pub collapse: usize,
    /// Once this many lines are kept in all, later files start collapsed.
    pub total: usize,
    /// A file shown on request keeps at most this many lines.
    pub shown: usize,
    /// New files bigger than this aren't read at all.
    pub untracked_bytes: u64,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        collapse: 2_000,
        total: 100_000,
        shown: 50_000,
        untracked_bytes: 1024 * 1024,
    };
    #[cfg(test)]
    const NONE: Limits = Limits {
        collapse: usize::MAX,
        total: usize::MAX,
        shown: usize::MAX,
        untracked_bytes: u64::MAX,
    };
}

/// Everything since `base`, committed or not, plus new files. Files in
/// `expanded` are kept even when big.
pub fn collect(
    worktree: &Path,
    base: Option<&str>,
    expanded: &HashSet<String>,
    limits: Limits,
) -> Result<Vec<FileDiff>> {
    let point = git::compare_point(worktree, base);
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--find-renames",
        "--full-index",
        "--src-prefix=a/",
        "--dst-prefix=b/",
    ];
    match &point {
        Some(point) => args.push(point),
        // No commits yet: show what's staged.
        None => args.extend(["--cached", git::EMPTY_TREE]),
    }
    let mut parser = Parser::new(expanded, limits);
    git::stream_lines(worktree, &args, |line| {
        parser.line(&String::from_utf8_lossy(line))
    })?;
    for path in git::untracked_files(worktree)? {
        parser.untracked(worktree, path.to_string_lossy().into_owned());
    }
    let mut files = parser.files;
    // In the order the CHANGES tree shows them, so the review matches it.
    crate::change_tree::sort(&mut files);
    for hunk in files.iter_mut().flat_map(|f| &mut f.hunks) {
        emphasize(&mut hunk.lines);
    }
    Ok(files)
}

/// Pairs the removed and added lines of each change in a hunk, first with
/// first, and shades the words that differ. Lines too unlike to be edits of
/// each other stay whole-line changes.
fn emphasize(lines: &mut [DiffLine]) {
    let mut i = 0;
    while i < lines.len() {
        if lines[i].kind != LineKind::Removed {
            i += 1;
            continue;
        }
        let removed = i;
        while i < lines.len() && lines[i].kind == LineKind::Removed {
            i += 1;
        }
        let added = i;
        while i < lines.len() && lines[i].kind == LineKind::Added {
            i += 1;
        }
        for k in 0..(added - removed).min(i - added) {
            let (old, new) = (removed + k, added + k);
            if let Some((a, b)) = changed_words(&lines[old].text, &lines[new].text) {
                lines[old].emphasis = a;
                lines[new].emphasis = b;
            }
        }
    }
}

type Ranges = Vec<Range<usize>>;

/// Longer lines, such as minified code, aren't compared by words.
const MAX_WORD_DIFF_LINE: usize = 1000;

/// The byte ranges that differ between two versions of a line, or `None`
/// when they're too different to be one line edited.
fn changed_words(old: &str, new: &str) -> Option<(Ranges, Ranges)> {
    if old.len() > MAX_WORD_DIFF_LINE || new.len() > MAX_WORD_DIFF_LINE {
        return None;
    }
    let diff = TextDiff::configure()
        .timeout(Duration::from_millis(10))
        .diff_unicode_words(old, new);
    if diff.ratio() < 0.5 {
        return None;
    }
    let (mut a, mut b) = (Vec::new(), Vec::new());
    let (mut i, mut j) = (0, 0);
    for change in diff.iter_all_changes() {
        let len = change.value().len();
        match change.tag() {
            ChangeTag::Equal => {
                i += len;
                j += len;
            }
            ChangeTag::Delete => {
                a.push(i..i + len);
                i += len;
            }
            ChangeTag::Insert => {
                b.push(j..j + len);
                j += len;
            }
        }
    }
    Some((join_ranges(a, old), join_ranges(b, new)))
}

/// Joins ranges that touch or have only spaces between them, so a changed
/// phrase is shaded as one.
fn join_ranges(ranges: Vec<Range<usize>>, text: &str) -> Vec<Range<usize>> {
    let mut joined: Vec<Range<usize>> = Vec::new();
    for range in ranges {
        match joined.last_mut() {
            Some(last) if text[last.end..range.start].chars().all(char::is_whitespace) => {
                last.end = range.end
            }
            _ => joined.push(range),
        }
    }
    joined
}

/// Syntax colours for each kept line, by file, hunk and line.
pub type DiffColors = Vec<Option<Vec<Vec<Spans>>>>;

/// Bigger files aren't highlighted.
const MAX_HIGHLIGHT_BYTES: u64 = 1024 * 1024;

/// Colours what `collect` found, highlighting each whole file before and
/// after: the old one from Git, the new one from disk. `cache` holds each
/// file's colours by blob id, so a reload only highlights what changed.
pub fn syntax_colors(
    worktree: &Path,
    files: &[FileDiff],
    cache: &Mutex<HashMap<String, Arc<FileColors>>>,
) -> DiffColors {
    let mut known = std::mem::take(&mut *cache.lock().unwrap_or_else(|e| e.into_inner()));
    let mut used = HashMap::new();
    let wanted: Vec<(usize, Language)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.hunks.is_empty())
        .filter_map(|(ix, f)| Language::for_path(&f.path).map(|l| (ix, l)))
        .collect();

    // The old versions come from Git, all in one go.
    let missing: Vec<String> = wanted
        .iter()
        .filter_map(|&(ix, _)| files[ix].old_id.clone())
        .filter(|id| !known.contains_key(id))
        .collect();
    let blobs = git::read_blobs(worktree, &missing, MAX_HIGHLIGHT_BYTES).unwrap_or_default();

    let mut colors: DiffColors = vec![None; files.len()];
    for (ix, language) in wanted {
        let file = &files[ix];
        let old = file.old_id.as_ref().and_then(|id| {
            lookup(&mut known, &mut used, id.clone(), language, || {
                blobs
                    .get(id)
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            })
        });
        // The new version is what's on disk. A file Git hasn't hashed is
        // known by its contents.
        let full = worktree.join(&file.path);
        let read_new = || {
            let metadata = fs::metadata(&full).ok()?;
            if !metadata.is_file() || metadata.len() > MAX_HIGHLIGHT_BYTES {
                return None;
            }
            fs::read(&full)
                .ok()
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        };
        let new = if file.status == FileStatus::Deleted {
            None
        } else if let Some(id) = &file.new_id {
            lookup(&mut known, &mut used, id.clone(), language, read_new)
        } else {
            read_new().and_then(|text| {
                let mut hasher = DefaultHasher::new();
                text.hash(&mut hasher);
                let key = format!("contents:{:x}", hasher.finish());
                lookup(&mut known, &mut used, key, language, || Some(text))
            })
        };
        if old.is_none() && new.is_none() {
            continue;
        }
        let line_colors = |line: &DiffLine| -> Spans {
            let found = match line.kind {
                LineKind::Removed => old.as_ref().zip(line.old),
                LineKind::Added | LineKind::Context => new.as_ref().zip(line.new),
                LineKind::Note => None,
            };
            found
                .and_then(|(colors, number)| colors.line(number, &line.text))
                .cloned()
                .unwrap_or_default()
        };
        colors[ix] = Some(
            file.hunks
                .iter()
                .map(|hunk| hunk.lines.iter().map(line_colors).collect())
                .collect(),
        );
    }
    // Keep only what this diff uses.
    *cache.lock().unwrap_or_else(|e| e.into_inner()) = used;
    colors
}

/// A file's colours from the cache, or highlighted from `text` and kept.
fn lookup(
    known: &mut HashMap<String, Arc<FileColors>>,
    used: &mut HashMap<String, Arc<FileColors>>,
    key: String,
    language: Language,
    text: impl FnOnce() -> Option<String>,
) -> Option<Arc<FileColors>> {
    if let Some(colors) = used.get(&key) {
        return Some(colors.clone());
    }
    let colors = match known.remove(&key) {
        Some(colors) => colors,
        None => Arc::new(highlight::highlight(language, &text()?)?),
    };
    used.insert(key, colors.clone());
    Some(colors)
}

/// Parses `git diff` output in the unified format.
#[cfg(test)]
pub fn parse(output: &str) -> Vec<FileDiff> {
    parse_with(output, &HashSet::new(), Limits::NONE)
}

#[cfg(test)]
fn parse_with(output: &str, expanded: &HashSet<String>, limits: Limits) -> Vec<FileDiff> {
    let mut parser = Parser::new(expanded, limits);
    for line in output.lines() {
        parser.line(line);
    }
    parser.files
}

/// Reads `git diff` output a line at a time, keeping what [`Limits`] allow.
struct Parser<'a> {
    files: Vec<FileDiff>,
    old_line: u32,
    new_line: u32,
    /// Header lines like `+++` only count as headers before the first hunk.
    in_hunk: bool,
    /// Lines kept so far, in all files.
    kept: usize,
    expanded: &'a HashSet<String>,
    limits: Limits,
}

impl<'a> Parser<'a> {
    fn new(expanded: &'a HashSet<String>, limits: Limits) -> Self {
        Self {
            files: Vec::new(),
            old_line: 0,
            new_line: 0,
            in_hunk: false,
            kept: 0,
            expanded,
            limits,
        }
    }

    /// Whether the current file may keep one more line. When it may not and
    /// wasn't asked for, it's collapsed and the lines it had are let go.
    fn keep_line(&mut self) -> bool {
        let Some(file) = self.files.last_mut() else {
            return false;
        };
        if file.collapsed {
            return false;
        }
        let has = file.kept_lines();
        if self.expanded.contains(&file.path) {
            if has < self.limits.shown {
                return true;
            }
            file.hidden_lines += 1;
            return false;
        }
        if has < self.limits.collapse && self.kept < self.limits.total {
            return true;
        }
        file.collapsed = true;
        file.hunks.clear();
        self.kept -= has;
        false
    }

    fn line(&mut self, line: &str) {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let path = header_path(rest).unwrap_or_default();
            self.files.push(FileDiff::new(path, FileStatus::Modified));
            self.in_hunk = false;
            return;
        }
        if self.files.is_empty() {
            return;
        }

        if let Some(header) = line.strip_prefix("@@") {
            let (old, new) = parse_hunk_header(header);
            self.old_line = old;
            self.new_line = new;
            self.in_hunk = true;
            if self.keep_line()
                && let Some(file) = self.files.last_mut()
            {
                file.hunks.push(Hunk {
                    header: line.to_string(),
                    lines: Vec::new(),
                });
            }
            return;
        }

        if self.in_hunk {
            let (kind, text) = match line.as_bytes().first() {
                Some(b'+') => (LineKind::Added, &line[1..]),
                Some(b'-') => (LineKind::Removed, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                Some(b'\\') => (LineKind::Note, line),
                // Some tools strip the space from empty context lines.
                None => (LineKind::Context, ""),
                _ => return,
            };
            let (old, new) = match kind {
                LineKind::Added => {
                    self.new_line += 1;
                    (None, Some(self.new_line - 1))
                }
                LineKind::Removed => {
                    self.old_line += 1;
                    (Some(self.old_line - 1), None)
                }
                LineKind::Context => {
                    self.old_line += 1;
                    self.new_line += 1;
                    (Some(self.old_line - 1), Some(self.new_line - 1))
                }
                LineKind::Note => (None, None),
            };
            let keep = self.keep_line();
            let Some(file) = self.files.last_mut() else {
                return;
            };
            match kind {
                LineKind::Added => file.additions += 1,
                LineKind::Removed => file.deletions += 1,
                _ => {}
            }
            if keep && let Some(hunk) = file.hunks.last_mut() {
                hunk.lines.push(DiffLine {
                    kind,
                    old,
                    new,
                    text: text.to_string(),
                    emphasis: Vec::new(),
                });
                self.kept += 1;
            }
            return;
        }

        let Some(file) = self.files.last_mut() else {
            return;
        };
        if let Some(ids) = line.strip_prefix("index ") {
            // `index <old>..<new> <mode>`; all zeros means there's none.
            let ids = ids.split(' ').next().unwrap_or_default();
            if let Some((old, new)) = ids.split_once("..") {
                let id = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_string());
                file.old_id = id(old);
                file.new_id = id(new);
            }
        } else if line.starts_with("new file mode") {
            file.status = FileStatus::Added;
        } else if line.starts_with("deleted file mode") {
            file.status = FileStatus::Deleted;
        } else if let Some(from) = line.strip_prefix("rename from ") {
            file.old_path = Some(unquote(from));
            file.status = FileStatus::Renamed;
        } else if let Some(to) = line.strip_prefix("rename to ") {
            file.path = unquote(to);
            file.status = FileStatus::Renamed;
        } else if line.starts_with("Binary files ") || line == "GIT binary patch" {
            file.binary = true;
        } else if let Some(path) = line.strip_prefix("+++ ") {
            if path != "/dev/null" {
                let path = unquote(path);
                file.path = path.strip_prefix("b/").unwrap_or(&path).to_string();
            }
        } else if let Some(path) = line.strip_prefix("--- ")
            && path != "/dev/null"
            && file.path.is_empty()
        {
            let path = unquote(path);
            file.path = path.strip_prefix("a/").unwrap_or(&path).to_string();
        }
    }

    /// A file Git doesn't know yet, shown as all added.
    fn untracked(&mut self, worktree: &Path, path: String) {
        let full = worktree.join(&path);
        self.files.push(FileDiff::new(path, FileStatus::Untracked));
        let Ok(metadata) = fs::symlink_metadata(&full) else {
            return;
        };
        if !metadata.is_file() {
            return;
        }
        if metadata.len() > self.limits.untracked_bytes {
            if let Some(file) = self.files.last_mut() {
                file.too_large = Some(metadata.len());
            }
            return;
        }
        let mut bytes = Vec::new();
        if fs::File::open(&full)
            .and_then(|mut f| f.read_to_end(&mut bytes))
            .is_err()
        {
            return;
        }
        if bytes.iter().take(8000).any(|&b| b == 0) {
            if let Some(file) = self.files.last_mut() {
                file.binary = true;
            }
            return;
        }
        let text = String::from_utf8_lossy(&bytes);
        let count = text.lines().count();
        if count > 0 {
            self.line(&format!("@@ -0,0 +1,{count} @@"));
            for line in text.lines() {
                self.line(&format!("+{line}"));
            }
        }
    }
}

/// `-12,5 +14,7 @@ fn main()` gives the first old and new line numbers.
fn parse_hunk_header(header: &str) -> (u32, u32) {
    let mut old = 1;
    let mut new = 1;
    for part in header.split_whitespace() {
        let number = |s: &str| s.split(',').next().and_then(|n| n.parse().ok());
        if let Some(rest) = part.strip_prefix('-') {
            old = number(rest).unwrap_or(1);
        } else if let Some(rest) = part.strip_prefix('+') {
            new = number(rest).unwrap_or(1);
        } else if part == "@@" {
            break;
        }
    }
    (old, new)
}

/// The path from `a/x b/x`. When old and new differ the later `rename to`
/// or `+++` line corrects it.
fn header_path(rest: &str) -> Option<String> {
    if let Some(quoted) = rest.strip_prefix('"') {
        let end = quoted.find("\" ")? + 1;
        let new = unquote(rest[end + 2..].trim());
        return Some(new.strip_prefix("b/").unwrap_or(&new).to_string());
    }
    // `a/P b/P`: the two halves have the same length when the path is unchanged.
    let len = rest.len();
    if len >= 7 && (len - 5).is_multiple_of(2) {
        let half = (len - 5) / 2;
        let (a, b) = (&rest[2..2 + half], &rest.get(5 + half..)?);
        if rest.starts_with("a/") && rest[2 + half..].starts_with(" b/") && a == *b {
            return Some(a.to_string());
        }
    }
    rest.rsplit_once(" b/").map(|(_, path)| path.to_string())
}

/// Undoes Git's C-style quoting of unusual paths: `"tab\there"`.
fn unquote(s: &str) -> String {
    let s = s.trim_end_matches('\t');
    let Some(inner) = s.strip_prefix('"').and_then(|s| s.strip_suffix('"')) else {
        return s.to_string();
    };
    let mut bytes = Vec::new();
    let mut chars = inner.bytes().peekable();
    while let Some(b) = chars.next() {
        if b != b'\\' {
            bytes.push(b);
            continue;
        }
        match chars.next() {
            Some(b'n') => bytes.push(b'\n'),
            Some(b't') => bytes.push(b'\t'),
            Some(b'r') => bytes.push(b'\r'),
            Some(b'"') => bytes.push(b'"'),
            Some(b'\\') => bytes.push(b'\\'),
            Some(d @ b'0'..=b'7') => {
                let mut value = (d - b'0') as u32;
                for _ in 0..2 {
                    if let Some(&next @ b'0'..=b'7') = chars.peek() {
                        value = value * 8 + (next - b'0') as u32;
                        chars.next();
                    }
                }
                bytes.push(value as u8);
            }
            Some(other) => bytes.push(other),
            None => {}
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};

    const SAMPLE: &str = "\
diff --git a/src/sync.ts b/src/sync.ts
index 1111111..2222222 100644
--- a/src/sync.ts
+++ b/src/sync.ts
@@ -1,3 +1,4 @@ export function sync()
 const a = 1;
-const b = 2;
+const b = 3;
+const c = 4;
 export {};
\\ No newline at end of file
diff --git a/old name.txt b/new name.txt
similarity index 100%
rename from old name.txt
rename to new name.txt
diff --git a/logo.png b/logo.png
new file mode 100644
index 0000000..3333333
Binary files /dev/null and b/logo.png differ
diff --git a/gone.txt b/gone.txt
deleted file mode 100644
--- a/gone.txt
+++ /dev/null
@@ -1 +0,0 @@
-bye
";

    #[test]
    fn parses_unified_diff() {
        let files = parse(SAMPLE);
        assert_eq!(files.len(), 4);

        let sync = &files[0];
        assert_eq!(sync.path, "src/sync.ts");
        assert_eq!((sync.additions, sync.deletions), (2, 1));
        let lines = &sync.hunks[0].lines;
        assert_eq!(lines[1].kind, LineKind::Removed);
        assert_eq!(lines[1].old, Some(2));
        assert_eq!(lines[3].new, Some(3));
        assert_eq!(lines[4].old, Some(3));
        assert_eq!(lines[4].new, Some(4));
        assert_eq!(lines[5].kind, LineKind::Note);

        assert_eq!(files[1].status, FileStatus::Renamed);
        assert_eq!(files[1].path, "new name.txt");
        assert_eq!(files[1].old_path.as_deref(), Some("old name.txt"));

        assert_eq!(files[2].path, "logo.png");
        assert!(files[2].binary);
        assert_eq!(files[2].status, FileStatus::Added);

        assert_eq!(files[3].path, "gone.txt");
        assert_eq!(files[3].status, FileStatus::Deleted);
    }

    /// A diff of files that each add `n` lines.
    fn adding(files: &[(&str, usize)]) -> String {
        let mut out = String::new();
        for (name, n) in files {
            out += &format!(
                "diff --git a/{name} b/{name}\n--- a/{name}\n+++ b/{name}\n@@ -0,0 +1,{n} @@\n"
            );
            for i in 0..*n {
                out += &format!("+line {i}\n");
            }
        }
        out
    }

    #[test]
    fn big_files_are_only_counted_unless_asked_for() {
        let limits = Limits {
            collapse: 20,
            total: 15,
            shown: 25,
            untracked_bytes: 100,
        };
        let diff = adding(&[("a", 10), ("big", 30), ("c", 3), ("d", 10)]);
        let summary = |files: &[FileDiff]| {
            files
                .iter()
                .map(|f| {
                    (
                        f.path.clone(),
                        f.kept_lines(),
                        f.collapsed,
                        f.hidden_lines,
                        f.additions,
                    )
                })
                .collect::<Vec<_>>()
        };
        let s = |p: &str| p.to_string();
        // `big` is past the total once it has 5 lines, so it collapses and
        // gives them back; `c` fits; `d` runs past the total too.
        assert_eq!(
            summary(&parse_with(&diff, &HashSet::new(), limits)),
            [
                (s("a"), 10, false, 0, 10),
                (s("big"), 0, true, 0, 30),
                (s("c"), 3, false, 0, 3),
                (s("d"), 0, true, 0, 10),
            ]
        );
        // Asked for, `big` keeps all it's allowed and counts the rest.
        let expanded = HashSet::from([s("big")]);
        assert_eq!(
            summary(&parse_with(&diff, &expanded, limits))[1],
            (s("big"), 25, false, 5, 30)
        );
    }

    #[test]
    fn huge_new_files_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("small.txt"), "a\nb\n").unwrap();
        fs::write(dir.path().join("huge.log"), "x\n".repeat(100)).unwrap();
        fs::write(dir.path().join("image.bin"), b"\x89PNG\0\0").unwrap();
        let limits = Limits {
            untracked_bytes: 100,
            ..Limits::DEFAULT
        };
        let none = HashSet::new();
        let mut parser = Parser::new(&none, limits);
        for name in ["small.txt", "huge.log", "image.bin"] {
            parser.untracked(dir.path(), name.into());
        }
        let [small, huge, image] = &parser.files[..] else {
            panic!("expected three files");
        };
        assert_eq!((small.additions, small.kept_lines()), (2, 2));
        assert_eq!(small.hunks[0].lines[1].new, Some(2));
        assert_eq!(huge.too_large, Some(200));
        assert!(huge.hunks.is_empty());
        assert!(image.binary);
    }

    fn line(kind: LineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old: None,
            new: None,
            text: text.into(),
            emphasis: Vec::new(),
        }
    }

    #[test]
    fn edited_lines_shade_only_the_words_that_changed() {
        let mut lines = vec![
            line(LineKind::Context, "fn sum() {"),
            line(LineKind::Removed, "    let total = a + b;"),
            line(LineKind::Removed, "    log(\"old\");"),
            line(LineKind::Added, "    let total = a + b + c;"),
            line(LineKind::Added, "    struct Unrelated { field: u8 }"),
            line(LineKind::Added, "    extra();"),
        ];
        emphasize(&mut lines);
        let shaded = |l: &DiffLine| -> Vec<String> {
            l.emphasis
                .iter()
                .map(|r| l.text[r.clone()].to_string())
                .collect()
        };
        assert!(lines[1].emphasis.is_empty());
        assert_eq!(shaded(&lines[3]).concat().trim(), "+ c");
        // Too different to be the same line edited: left whole.
        assert!(lines[2].emphasis.is_empty() && lines[4].emphasis.is_empty());
        // Nothing to pair with.
        assert!(lines[5].emphasis.is_empty());

        let (old, new) = changed_words("let x = old_name(1);", "let x = new_name(1);").unwrap();
        // "old_name" and "new_name" are bytes 8 to 16 on both sides.
        assert_eq!((old.len(), new.len()), (1, 1));
        assert_eq!((old[0].clone(), new[0].clone()), (8..16, 8..16));
    }

    #[test]
    fn colours_come_from_the_whole_old_and_new_files() {
        let (_dir, repo) = repo();
        fs::write(
            repo.join("lib.rs"),
            "/* start\n   old words\n*/\nfn a() {}\n",
        )
        .unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "lib"]);
        fs::write(
            repo.join("lib.rs"),
            "/* start\n   new words\n*/\nfn a() {}\nfn b() {}\n",
        )
        .unwrap();
        fs::write(repo.join("new.py"), "def f():\n    return 1\n").unwrap();

        let files = collect(&repo, None, &HashSet::new(), Limits::DEFAULT).unwrap();
        let cache = Mutex::new(HashMap::new());
        let colors = syntax_colors(&repo, &files, &cache);
        let names = |f: usize, kind: LineKind| -> Vec<(String, &str)> {
            let file = &files[f];
            let (h, l) = file
                .hunks
                .iter()
                .enumerate()
                .find_map(|(h, hunk)| {
                    hunk.lines
                        .iter()
                        .position(|line| line.kind == kind)
                        .map(|l| (h, l))
                })
                .unwrap();
            let text = &file.hunks[h].lines[l].text;
            colors[f].as_ref().unwrap()[h][l]
                .iter()
                .map(|(r, ix)| {
                    (
                        text[r.start as usize..r.end as usize].to_string(),
                        highlight::name(*ix),
                    )
                })
                .collect()
        };
        assert_eq!(files[0].path, "lib.rs");
        // Both sides of the edit are inside a comment, which only the whole
        // file shows.
        assert_eq!(
            names(0, LineKind::Removed),
            [("   old words".into(), "comment")]
        );
        assert_eq!(
            names(0, LineKind::Added)[0],
            ("   new words".into(), "comment")
        );
        assert_eq!(files[1].path, "new.py");
        assert!(names(1, LineKind::Added).contains(&("def".into(), "keyword")));

        // The old file, the new one and the new Python file are cached; a
        // second pass highlights nothing again.
        assert_eq!(cache.lock().unwrap().len(), 3);
        let again = syntax_colors(&repo, &files, &cache);
        assert_eq!(again[0], colors[0]);
    }

    #[test]
    fn unquotes_paths() {
        assert_eq!(unquote("\"a\\tb\""), "a\tb");
        assert_eq!(unquote("\"caf\\303\\251\""), "café");
        assert_eq!(header_path("a/x y b/x y").as_deref(), Some("x y"));
    }

    #[test]
    fn collects_committed_uncommitted_and_new_files() {
        let (_dir, repo) = repo();
        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();

        fs::write(worktree.join("committed.txt"), "one\n").unwrap();
        git(&worktree, &["add", "."]);
        git(&worktree, &["commit", "-qm", "c"]);
        fs::write(worktree.join("README.md"), "hello\nworld\n").unwrap();
        fs::write(worktree.join("new.txt"), "fresh\nfile\n").unwrap();
        // Main moving on afterwards must not show up as our change.
        fs::write(repo.join("main-only.txt"), "x").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "main"]);

        let files = collect(&worktree, Some("main"), &HashSet::new(), Limits::DEFAULT).unwrap();
        let summary: Vec<_> = files.iter().map(|f| (f.path.as_str(), f.status)).collect();
        assert_eq!(
            summary,
            // The CHANGES tree's order: case doesn't sort capitals first.
            [
                ("committed.txt", FileStatus::Added),
                ("new.txt", FileStatus::Untracked),
                ("README.md", FileStatus::Modified),
            ]
        );
        let new = files.iter().find(|f| f.path == "new.txt").unwrap();
        assert_eq!(new.additions, 2);
        assert_eq!(
            git::changed_files(&worktree, Some("main")).unwrap().len(),
            3
        );
    }
}
