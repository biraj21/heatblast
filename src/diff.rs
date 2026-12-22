//! Collects a worktree's changes for review: everything since its branch
//! split from the base, committed or not, including new files.
//!
//! Git's output is read as bytes. File names are kept as the bytes Git
//! gives (on Unix a name needn't be UTF-8), and only their labels are
//! converted for display, so two names that differ only in bytes that
//! aren't UTF-8 stay two files.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use similar::{ChangeTag, TextDiff};

use anyhow::Result;

use crate::git;
use crate::highlight::{self, FileColors, Language, Spans};
use crate::text;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileStatus {
    Added,
    Deleted,
    Modified,
    Renamed,
    /// New and not yet added to Git.
    Untracked,
    /// Changed in what's staged or committed, but the file on disk is as it
    /// was at the base: an edit staged, then undone on disk. The disk shows
    /// no change, yet `git commit` or a push would still carry one.
    Staged,
    /// Removed from the index while an untracked file remains at the path.
    StagedRemoval,
}

impl FileStatus {
    pub fn letter(self) -> &'static str {
        match self {
            FileStatus::Added => "A",
            FileStatus::Deleted => "D",
            FileStatus::Modified => "M",
            FileStatus::Renamed => "R",
            FileStatus::Untracked => "U",
            FileStatus::Staged => "S",
            FileStatus::StagedRemoval => "D/U",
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
    /// The line, or its first [`Limits::line_bytes`] bytes when `cut`.
    pub text: String,
    /// Whether the line went on past `text`: minified code or data, whose
    /// rest is never drawn and so never kept.
    pub cut: bool,
    /// The words that changed, in an edited line paired with its old or
    /// new version. Byte ranges in `text`.
    pub emphasis: Vec<Range<usize>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
    /// [`text::fnv1a`] of every line as Git wrote it, header first, cut
    /// lines whole, read only where hunks can be staged (0 elsewhere): a
    /// hunk read again matches the one shown only when every byte does.
    pub digest: u64,
}

/// Adds the hash of one more line to a hunk's [`Hunk::digest`].
pub(crate) fn digest_line(digest: u64, line_hash: u64) -> u64 {
    text::fnv1a(digest, &line_hash.to_le_bytes())
}

/// A new file that wasn't read, and so has only its size to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Unread {
    /// Bigger than [`Limits::untracked_bytes`]: never read.
    TooLarge(u64),
    /// Not read because the review already holds as much as it keeps; it's
    /// read when asked for.
    Later(u64),
}

impl Unread {
    pub fn bytes(self) -> u64 {
        match self {
            Unread::TooLarge(bytes) | Unread::Later(bytes) => bytes,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileDiff {
    /// The file's path in the worktree, as Git names it.
    pub path: PathBuf,
    pub old_path: Option<PathBuf>,
    pub status: FileStatus,
    /// The blobs before and after, as Git names them, for highlighting.
    pub old_id: Option<String>,
    pub new_id: Option<String>,
    pub binary: bool,
    /// A new file that wasn't read.
    pub unread: Option<Unread>,
    /// Too many changed lines to show unless asked: only counted.
    pub collapsed: bool,
    /// Lines past [`Limits::shown`] in a file shown on request.
    pub hidden_lines: usize,
    pub hunks: Vec<Hunk>,
    pub additions: usize,
    pub deletions: usize,
    /// The new side is the staged version, not the file on disk: in the
    /// staged diff, whose colours then come from the index.
    pub new_from_index: bool,
    /// A symlink or submodule on either side, or a type change: a hunk of it
    /// means nothing on its own.
    pub special: bool,
    /// Lines in `hunks`, counted as they're added rather than summed for
    /// each new one.
    kept: usize,
    kept_bytes: usize,
}

impl FileDiff {
    /// A modified file with no lines, for tests that only need its path.
    #[cfg(test)]
    pub fn named(path: &str) -> Self {
        Self::new(path.into(), FileStatus::Modified)
    }

    pub(crate) fn new(path: PathBuf, status: FileStatus) -> Self {
        Self {
            path,
            old_path: None,
            status,
            old_id: None,
            new_id: None,
            binary: false,
            unread: None,
            collapsed: false,
            hidden_lines: 0,
            hunks: Vec::new(),
            additions: 0,
            deletions: 0,
            new_from_index: false,
            special: false,
            kept: 0,
            kept_bytes: 0,
        }
    }

    #[cfg(test)]
    pub fn kept_lines(&self) -> usize {
        self.kept
    }

    /// Whether every changed line is kept as Git gave it, so a hunk can be
    /// staged on its own: not binary, not cut short, nothing left out.
    pub fn whole(&self) -> bool {
        !self.binary
            && !self.collapsed
            && self.unread.is_none()
            && self.hidden_lines == 0
            && !self.hunks.is_empty()
    }

    /// The folder it's in, as shown beside its name: empty at the top.
    pub fn folder(&self) -> String {
        self.path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// The path as shown to people. Bytes that aren't UTF-8 show as `�`; the
    /// path itself keeps them.
    pub fn label(&self) -> String {
        self.path.to_string_lossy().into_owned()
    }

    /// What the file is called, without its folders.
    pub fn name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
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
    /// Once this many bytes of lines are kept in all, later files start
    /// collapsed too: a few files of very long lines weigh as much as many.
    pub total_bytes: usize,
    /// A file shown on request keeps at most this many lines.
    pub shown: usize,
    /// Files shown on request keep at most this many lines between them,
    /// however many are asked for in a session.
    pub shown_total: usize,
    /// A line keeps at most this many bytes. Only the first few hundred
    /// characters are drawn, so the rest of a minified line is never kept.
    pub line_bytes: usize,
    /// New files bigger than this aren't read at all.
    pub untracked_bytes: u64,
    /// New files are read up to this many bytes in all; the rest wait until
    /// asked for. A folder of new files nothing ignores (a fresh
    /// `node_modules`) would otherwise be read on every refresh.
    pub untracked_total: u64,
}

impl Limits {
    pub const DEFAULT: Limits = Limits {
        collapse: 2_000,
        total: 100_000,
        total_bytes: 32 * 1024 * 1024,
        shown: 50_000,
        shown_total: 200_000,
        line_bytes: 4096,
        untracked_bytes: text::MAX_READ_BYTES,
        untracked_total: 16 * 1024 * 1024,
    };
    #[cfg(test)]
    const NONE: Limits = Limits {
        collapse: usize::MAX,
        total: usize::MAX,
        total_bytes: usize::MAX,
        shown: usize::MAX,
        shown_total: usize::MAX,
        line_bytes: usize::MAX,
        untracked_bytes: u64::MAX,
        untracked_total: u64::MAX,
    };
}

/// A worktree's changes, and what they're compared with.
pub struct Changes {
    pub files: Vec<FileDiff>,
    pub compared: git::Comparison,
}

impl Changes {
    /// Each file's status, as [`git::changed_files`] gives it: the review and
    /// the change counts come from the same Git answer.
    pub fn statuses(&self) -> BTreeMap<PathBuf, FileStatus> {
        self.files
            .iter()
            .map(|file| (file.path.clone(), file.status))
            .collect()
    }
}

/// How every diff Heatblast reads is asked for, so a hunk read again to be
/// staged is cut exactly as the one shown was. Each caller adds what to
/// compare.
pub const DIFF_ARGS: &[&str] = &[
    "-c",
    "core.quotePath=false",
    "diff",
    "--no-color",
    "--unified=3",
    "--no-ext-diff",
    "--no-textconv",
    // One line per submodule, whatever `diff.submodule` the user set:
    // its log or its own diff would read as lines of the file before.
    "--submodule=short",
    "--find-renames",
    "--full-index",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// Streams `git diff` with [`DIFF_ARGS`] and `extra`, on the private index,
/// into `parser`.
pub(crate) fn stream_diff(
    worktree: &Path,
    index: &git::PrivateIndex,
    extra: &[&str],
    parser: &mut Parser,
) -> Result<()> {
    let args: Vec<&str> = DIFF_ARGS.iter().chain(extra).copied().collect();
    let line_bytes = parser.limits.line_bytes;
    git::stream_command(
        index.command(worktree).args(&args),
        &args,
        line_bytes,
        parser.wants_hashes(),
        &mut |line, cut, hash| parser.line_hashed(line, cut, hash),
    )
}

/// Everything since `base`, committed or not, plus new files. Files in
/// `expanded` are kept even when big.
#[cfg(test)]
pub fn collect(
    worktree: &Path,
    base: Option<&str>,
    expanded: &HashSet<PathBuf>,
    limits: Limits,
) -> Result<Changes> {
    let compared = git::comparison(worktree, base)?;
    let index = git::PrivateIndex::of(worktree)?;
    let untracked = git::untracked_with(&mut index.command(worktree))?;
    collect_with(
        worktree,
        &index,
        compared,
        expanded,
        limits,
        &untracked,
        &[],
    )
}

/// The review's tracked files, read; its new files are added after.
pub(crate) struct Tracked<'a> {
    parser: Parser<'a>,
    compared: git::Comparison,
}

/// The first half of the review: everything Git tracks that changed since
/// `compared`, on an index copy already made. The diff and the staged
/// names are read at once.
pub(crate) fn collect_tracked<'a>(
    worktree: &Path,
    index: &git::PrivateIndex,
    compared: git::Comparison,
    expanded: &'a HashSet<PathBuf>,
    limits: Limits,
) -> Result<Tracked<'a>> {
    let mut parser = Parser::new(expanded, limits);
    let (streamed, staged) = std::thread::scope(|scope| {
        let staged = scope.spawn(|| git::staged_names(index, worktree, &compared));
        let streamed = stream_diff(
            worktree,
            index,
            &["--end-of-options", &compared.point, "--"],
            &mut parser,
        );
        (
            streamed,
            staged.join().expect("reading staged names panicked"),
        )
    });
    streamed?;
    let changed: HashSet<&Path> = parser.files.iter().map(|f| f.path.as_path()).collect();
    let staged_only: Vec<PathBuf> = staged?
        .into_iter()
        .filter(|path| !changed.contains(path.as_path()))
        .collect();
    for path in staged_only {
        parser.files.push(FileDiff::new(path, FileStatus::Staged));
    }
    Ok(Tracked { parser, compared })
}

/// [`collect`], on an index copy already made, with the new files already
/// listed. `read` holds new files already read for another view: one read
/// whole is reused rather than read again.
#[cfg(test)]
pub(crate) fn collect_with(
    worktree: &Path,
    index: &git::PrivateIndex,
    compared: git::Comparison,
    expanded: &HashSet<PathBuf>,
    limits: Limits,
    untracked: &[PathBuf],
    read: &[FileDiff],
) -> Result<Changes> {
    let tracked = collect_tracked(worktree, index, compared, expanded, limits)?;
    Ok(collect_untracked(worktree, tracked, untracked, read))
}

/// The second half of the review: the new files, each a row of its own or
/// joined to a staged deletion of the same path.
pub(crate) fn collect_untracked(
    worktree: &Path,
    tracked: Tracked<'_>,
    untracked: &[PathBuf],
    read: &[FileDiff],
) -> Changes {
    let Tracked {
        mut parser,
        compared,
    } = tracked;
    let expanded = parser.expanded;
    let tracked_rows: HashMap<_, _> = parser
        .files
        .iter()
        .enumerate()
        .map(|(ix, file)| (file.path.clone(), ix))
        .collect();
    let read: HashMap<&Path, &FileDiff> = read
        .iter()
        .filter(|f| f.status == FileStatus::Untracked)
        .map(|f| (f.path.as_path(), f))
        .collect();
    for path in untracked {
        let existing = tracked_rows.get(path).copied();
        match read.get(path.as_path()) {
            // Read whole already, or not asked for here either.
            Some(file)
                if (file.unread.is_none() && !file.collapsed) || !expanded.contains(path) =>
            {
                parser.files.push((*file).clone());
            }
            _ => parser.untracked(worktree, path.clone()),
        }
        if let Some(ix) = existing {
            let untracked = parser.files.pop().expect("untracked file was added");
            let file = &mut parser.files[ix];
            file.status = FileStatus::StagedRemoval;
            file.unread = untracked.unread;
            file.collapsed |= untracked.collapsed;
            file.binary |= untracked.binary;
            file.hidden_lines += untracked.hidden_lines;
            file.additions += untracked.additions;
            file.hunks.extend(untracked.hunks);
        }
    }
    let mut files = parser.files;
    // In the order the CHANGES tree shows them, so the review matches it.
    crate::change_tree::sort(&mut files);
    let mut words = WordBudget::new();
    for hunk in files.iter_mut().flat_map(|f| &mut f.hunks) {
        emphasize(&mut hunk.lines, &mut words);
    }
    Changes { files, compared }
}

/// How long shading changed words may take in one diff. Comparing two long
/// unrelated lines takes about a third of a millisecond, and a rewritten
/// file has thousands of them; past this, lines not compared before are
/// shown whole.
const WORD_TIME: Duration = Duration::from_millis(200);

pub(crate) struct WordBudget {
    until: Instant,
}

impl WordBudget {
    pub(crate) fn new() -> Self {
        Self {
            until: Instant::now() + WORD_TIME,
        }
    }
}

type Ranges = Vec<Range<usize>>;
type Shading = Option<(Ranges, Ranges)>;

/// What word shading found for pairs of lines, by a hash of the two, kept
/// between refreshes so one after an agent's edit only compares the lines
/// that changed. Emptied when it grows past [`WORDS_KEPT`].
static WORDS: Mutex<Option<HashMap<u64, Shading>>> = Mutex::new(None);
const WORDS_KEPT: usize = 50_000;

/// [`changed_words`], from what was found before when it can be.
fn changed_words_cached(old: &str, new: &str, budget: &mut WordBudget) -> Shading {
    let mut hasher = DefaultHasher::new();
    (old, new).hash(&mut hasher);
    let key = hasher.finish();
    if let Some(found) = WORDS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .and_then(|words| words.get(&key))
    {
        return found.clone();
    }
    if Instant::now() > budget.until {
        return None;
    }
    let found = changed_words(old, new);
    let mut words = WORDS.lock().unwrap_or_else(|e| e.into_inner());
    let words = words.get_or_insert_with(HashMap::new);
    if words.len() >= WORDS_KEPT {
        words.clear();
    }
    words.insert(key, found.clone());
    found
}

/// Pairs the removed and added lines of each change in a hunk, first with
/// first, and shades the words that differ. Lines too unlike to be edits of
/// each other stay whole-line changes. Git's "\ No newline" note between
/// the two sides doesn't part them: it's how an edit to a last line without
/// a newline reads.
pub(crate) fn emphasize(lines: &mut [DiffLine], budget: &mut WordBudget) {
    // The lines that aren't notes, by index.
    let order: Vec<usize> = (0..lines.len())
        .filter(|&ix| lines[ix].kind != LineKind::Note)
        .collect();
    let kind = |lines: &[DiffLine], i: usize| lines[order[i]].kind;
    let mut i = 0;
    while i < order.len() {
        if kind(lines, i) != LineKind::Removed {
            i += 1;
            continue;
        }
        let removed = i;
        while i < order.len() && kind(lines, i) == LineKind::Removed {
            i += 1;
        }
        let added = i;
        while i < order.len() && kind(lines, i) == LineKind::Added {
            i += 1;
        }
        for k in 0..(added - removed).min(i - added) {
            let (old, new) = (order[removed + k], order[added + k]);
            if lines[old].cut || lines[new].cut {
                continue;
            }
            if let Some((a, b)) = changed_words_cached(&lines[old].text, &lines[new].text, budget) {
                lines[old].emphasis = a;
                lines[new].emphasis = b;
            }
        }
    }
}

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

/// Old blobs read from Git for one colouring, at most, in all.
const MAX_BLOB_BYTES: u64 = 64 * 1024 * 1024;

/// Each file's colours, by its language and blob id (or contents), so a
/// reload only highlights what changed.
#[derive(Default)]
pub struct ColorCache {
    /// The colours, and the last colouring that used them.
    entries: HashMap<String, (Arc<FileColors>, u64)>,
    /// Colourings started, which numbers each one.
    passes: u64,
}

/// Colours what `collect` found, highlighting each whole file before and
/// after: the old one from Git, the new one from disk.
///
/// The cache is only locked to look up and to store, never while a file
/// is highlighted, so colourings that overlap (a reload while the last one
/// runs) each find what the other kept. Each one drops what neither it nor
/// a later one used.
pub fn syntax_colors(worktree: &Path, files: &[FileDiff], cache: &Mutex<ColorCache>) -> DiffColors {
    let lock = || cache.lock().unwrap_or_else(|e| e.into_inner());
    let pass = {
        let mut cache = lock();
        cache.passes += 1;
        cache.passes
    };
    let wanted: Vec<(usize, Language)> = files
        .iter()
        .enumerate()
        .filter(|(_, f)| !f.hunks.is_empty())
        .filter_map(|(ix, f)| Language::for_path(&f.path).map(|l| (ix, l)))
        .collect();
    let key = |language: Language, id: &str| format!("{}:{id}", language.name());
    // What's known already, taken out by reference.
    let known = |key: &str| -> Option<Arc<FileColors>> {
        let mut cache = lock();
        let (colors, used) = cache.entries.get_mut(key)?;
        *used = (*used).max(pass);
        Some(colors.clone())
    };
    let mut found: HashMap<String, Arc<FileColors>> = HashMap::new();
    let mut highlight = |key: String, language: Language, text: &dyn Fn() -> Option<String>| {
        if let Some(colors) = found.get(&key) {
            return Some(colors.clone());
        }
        let colors = match known(&key) {
            Some(colors) => colors,
            None => Arc::new(highlight::highlight(language, &text()?)?),
        };
        found.insert(key, colors.clone());
        Some(colors)
    };

    // The old versions come from Git, all in one go, and so do staged new
    // ones, which may differ from the file on disk.
    let missing: Vec<String> = wanted
        .iter()
        .flat_map(|&(ix, language)| {
            let file = &files[ix];
            let new = file.new_id.as_ref().filter(|_| file.new_from_index);
            [file.old_id.as_ref(), new]
                .into_iter()
                .flatten()
                .filter(move |id| !lock().entries.contains_key(&key(language, id)))
                .cloned()
        })
        .collect();
    let blobs = git::read_blobs(worktree, &missing, text::MAX_READ_BYTES, MAX_BLOB_BYTES)
        .unwrap_or_default();

    let mut colors: DiffColors = vec![None; files.len()];
    for (ix, language) in wanted {
        let file = &files[ix];
        let old = file.old_id.as_ref().and_then(|id| {
            highlight(key(language, id), language, &|| {
                blobs
                    .get(id)
                    .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            })
        });
        // The new version is what's on disk, or what's staged. One on disk
        // is known by what was read, not by Git's id for it: an agent may
        // have written to it since the diff was read, and its colours kept
        // under that id would leave its lines plain until the id changed.
        let full = worktree.join(&file.path);
        let new = if file.status == FileStatus::Deleted {
            None
        } else if file.new_from_index {
            file.new_id.as_ref().and_then(|id| {
                highlight(key(language, id), language, &|| {
                    blobs
                        .get(id)
                        .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
                })
            })
        } else {
            read_text(&full).and_then(|text| {
                let mut hasher = DefaultHasher::new();
                text.hash(&mut hasher);
                let id = format!("contents:{:x}", hasher.finish());
                highlight(key(language, &id), language, &|| Some(text.clone()))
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
                .filter(|_| !line.cut)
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
    let mut cache = lock();
    for (key, colors) in found {
        cache.entries.insert(key, (colors, pass));
    }
    // Keep only what this colouring or a later one used.
    cache.entries.retain(|_, (_, used)| *used >= pass);
    colors
}

/// A file on disk as text, if it's a file small enough to colour.
fn read_text(path: &Path) -> Option<String> {
    let file = fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(text::MAX_READ_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > text::MAX_READ_BYTES {
        return None;
    }
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// Parses `git diff` output in the unified format.
#[cfg(test)]
pub fn parse(output: &str) -> Vec<FileDiff> {
    parse_with(output, &HashSet::new(), Limits::NONE)
}

#[cfg(test)]
fn parse_with(output: &str, expanded: &HashSet<PathBuf>, limits: Limits) -> Vec<FileDiff> {
    let mut parser = Parser::new(expanded, limits);
    for line in output.lines() {
        parser.line(line.as_bytes(), false);
    }
    parser.files
}

/// Reads `git diff` output a line at a time, keeping what [`Limits`] allow.
pub(crate) struct Parser<'a> {
    pub(crate) files: Vec<FileDiff>,
    old_line: u32,
    new_line: u32,
    /// Header lines like `+++` only count as headers before the first hunk.
    in_hunk: bool,
    keep_hunk: bool,
    /// The current file is the second half of a type change (a file that
    /// became a symlink, say), which Git shows as a deletion and then an
    /// addition of the same path; the two are read as one change.
    type_change: bool,
    /// In a section that isn't a two-sided diff (a conflict's combined
    /// diff), skipped to the next `diff --git`.
    skipping: bool,
    /// Lines and bytes kept so far, in all files.
    kept: usize,
    kept_bytes: usize,
    /// Lines kept so far in files shown on request.
    kept_shown: usize,
    kept_shown_bytes: usize,
    /// Bytes of new files read so far.
    untracked_read: u64,
    untracked_shown: u64,
    /// Whether hunks get a [`Hunk::digest`].
    hashing: bool,
    pub(crate) expanded: &'a HashSet<PathBuf>,
    pub(crate) limits: Limits,
}

impl<'a> Parser<'a> {
    pub(crate) fn new(expanded: &'a HashSet<PathBuf>, limits: Limits) -> Self {
        Self {
            files: Vec::new(),
            old_line: 0,
            new_line: 0,
            in_hunk: false,
            keep_hunk: false,
            type_change: false,
            skipping: false,
            kept: 0,
            kept_bytes: 0,
            kept_shown: 0,
            kept_shown_bytes: 0,
            untracked_read: 0,
            untracked_shown: 0,
            hashing: false,
            expanded,
            limits,
        }
    }

    /// Gives each hunk a [`Hunk::digest`], for diffs whose hunks can be
    /// staged.
    pub(crate) fn hashing(mut self) -> Self {
        self.hashing = true;
        self
    }

    /// Whether this parser hashes lines, so its caller should pass each
    /// line's hash to [`Parser::line_hashed`].
    pub(crate) fn wants_hashes(&self) -> bool {
        self.hashing
    }

    /// Whether the current file may keep one more line. When it may not and
    /// wasn't asked for, it's collapsed and the lines it had are let go.
    fn keep_line(&mut self, bytes: usize) -> bool {
        let Some(file) = self.files.last_mut() else {
            return false;
        };
        if file.collapsed {
            return false;
        }
        let has = file.kept;
        if self.expanded.contains(&file.path) {
            if has < self.limits.shown
                && self.kept_shown < self.limits.shown_total
                && bytes
                    <= self
                        .limits
                        .total_bytes
                        .saturating_sub(self.kept_shown_bytes)
            {
                return true;
            }
            file.hidden_lines += 1;
            return false;
        }
        if has < self.limits.collapse
            && self.kept < self.limits.total
            && bytes <= self.limits.total_bytes.saturating_sub(self.kept_bytes)
        {
            return true;
        }
        file.collapsed = true;
        self.kept_bytes -= std::mem::take(&mut file.kept_bytes);
        file.hunks.clear();
        file.kept = 0;
        self.kept -= has;
        false
    }

    fn account_bytes(&mut self, bytes: usize) {
        let file = self.files.last_mut().expect("keeping a line of a file");
        file.kept_bytes += bytes;
        if self.expanded.contains(&file.path) {
            self.kept_shown_bytes += bytes;
        } else {
            self.kept_bytes += bytes;
        }
    }

    /// One line of `git diff`, cut at [`Limits::line_bytes`] when `cut`.
    pub(crate) fn line(&mut self, line: &[u8], cut: bool) {
        let hash = if self.hashing {
            text::fnv1a(text::FNV_START, line)
        } else {
            0
        };
        self.line_hashed(line, cut, hash);
    }

    /// [`Parser::line`], with the hash of the whole line, cut or not, when
    /// [`Parser::wants_hashes`].
    pub(crate) fn line_hashed(&mut self, line: &[u8], cut: bool, hash: u64) {
        if let Some(rest) = line.strip_prefix(b"diff --git ") {
            let path = header_path(rest).unwrap_or_default();
            self.files.push(FileDiff::new(
                git::path_from_bytes(&path),
                FileStatus::Modified,
            ));
            self.in_hunk = false;
            self.keep_hunk = false;
            self.type_change = false;
            self.skipping = false;
            return;
        }
        // A conflicted file: `diff --cc` in the working tree's diff, a
        // `* Unmerged path` line in the staged one. Its lines would
        // otherwise join the file before; it's listed with the conflicts.
        if line.starts_with(b"diff --cc ")
            || line.starts_with(b"diff --combined ")
            || line.starts_with(b"* Unmerged path ")
        {
            self.skipping = true;
            self.in_hunk = false;
            self.keep_hunk = false;
            return;
        }
        if self.files.is_empty() || self.skipping {
            return;
        }

        if line.starts_with(b"@@") {
            let header = String::from_utf8_lossy(line);
            let (old, new) = parse_hunk_header(&header[2..]);
            self.old_line = old;
            self.new_line = new;
            self.in_hunk = true;
            self.keep_hunk = self.keep_line(header.len());
            if self.keep_hunk {
                self.account_bytes(header.len());
                let file = self.files.last_mut().expect("keeping a hunk of a file");
                file.hunks.push(Hunk {
                    header: header.into_owned(),
                    lines: Vec::new(),
                    digest: if self.hashing {
                        digest_line(text::FNV_START, hash)
                    } else {
                        0
                    },
                });
            }
            return;
        }

        if self.in_hunk {
            let (kind, text) = match line.first() {
                Some(b'+') => (LineKind::Added, &line[1..]),
                Some(b'-') => (LineKind::Removed, &line[1..]),
                Some(b' ') => (LineKind::Context, &line[1..]),
                Some(b'\\') => (LineKind::Note, line),
                // Some tools strip the space from empty context lines.
                None => (LineKind::Context, &line[..0]),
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
            let text = String::from_utf8_lossy(text);
            let keep = self.keep_hunk && self.keep_line(text.len());
            if keep {
                self.account_bytes(text.len());
            }
            let shown = keep
                && self
                    .files
                    .last()
                    .is_some_and(|f| self.expanded.contains(&f.path));
            let Some(file) = self.files.last_mut() else {
                return;
            };
            if !self.keep_hunk && !file.collapsed && self.expanded.contains(&file.path) {
                file.hidden_lines += 1;
            }
            match kind {
                LineKind::Added => file.additions += 1,
                LineKind::Removed => file.deletions += 1,
                _ => {}
            }
            if keep && let Some(hunk) = file.hunks.last_mut() {
                if self.hashing {
                    hunk.digest = digest_line(hunk.digest, hash);
                }
                hunk.lines.push(DiffLine {
                    kind,
                    old,
                    new,
                    text: text.into_owned(),
                    cut,
                    emphasis: Vec::new(),
                });
                file.kept += 1;
                self.kept += 1;
                if shown {
                    self.kept_shown += 1;
                }
            }
            return;
        }

        if line.starts_with(b"new file mode") && self.joins_previous() {
            // The addition half of a type change: read on into the deletion
            // before it, which becomes one modified file.
            self.files.pop();
            self.type_change = true;
            if let Some(file) = self.files.last_mut() {
                file.status = FileStatus::Modified;
                file.special = true;
            }
            return;
        }
        let type_change = self.type_change;
        let Some(file) = self.files.last_mut() else {
            return;
        };
        // Header lines that name a mode: a symlink's or a submodule's.
        if (line.starts_with(b"index ")
            || line.starts_with(b"new ")
            || line.starts_with(b"old ")
            || line.starts_with(b"deleted "))
            && (line.ends_with(b" 120000") || line.ends_with(b" 160000"))
        {
            file.special = true;
        }
        if let Some(ids) = line.strip_prefix(b"index ") {
            // `index <old>..<new> <mode>`; all zeros means there's none.
            let ids = String::from_utf8_lossy(ids);
            let ids = ids.split(' ').next().unwrap_or_default();
            if let Some((old, new)) = ids.split_once("..") {
                let id = |id: &str| (!id.bytes().all(|b| b == b'0')).then(|| id.to_string());
                if !type_change {
                    file.old_id = id(old);
                }
                file.new_id = id(new);
            }
        } else if line.starts_with(b"new file mode") {
            file.status = FileStatus::Added;
        } else if line.starts_with(b"deleted file mode") {
            file.status = FileStatus::Deleted;
        } else if let Some(from) = line.strip_prefix(b"rename from ") {
            file.old_path = Some(git::path_from_bytes(&unquote(from)));
            file.status = FileStatus::Renamed;
        } else if let Some(to) = line.strip_prefix(b"rename to ") {
            file.path = git::path_from_bytes(&unquote(to));
            file.status = FileStatus::Renamed;
        } else if line.starts_with(b"Binary files ") || line == b"GIT binary patch" {
            file.binary = true;
        } else if let Some(path) = line.strip_prefix(b"+++ ") {
            if path != b"/dev/null" {
                let path = unquote(path);
                file.path = git::path_from_bytes(path.strip_prefix(b"b/").unwrap_or(&path));
            }
        } else if let Some(path) = line.strip_prefix(b"--- ")
            && path != b"/dev/null"
            && file.path.as_os_str().is_empty()
        {
            let path = unquote(path);
            file.path = git::path_from_bytes(path.strip_prefix(b"a/").unwrap_or(&path));
        }
    }

    /// Whether the file just started is the same path as a deletion just
    /// before it: how Git shows a type change.
    fn joins_previous(&self) -> bool {
        let [.., before, current] = self.files.as_slice() else {
            return false;
        };
        before.status == FileStatus::Deleted
            && before.path == current.path
            && current.hunks.is_empty()
    }

    /// A file Git doesn't know yet, shown as all added.
    pub(crate) fn untracked(&mut self, worktree: &Path, path: PathBuf) {
        let full = worktree.join(&path);
        let asked = self.expanded.contains(&path);
        // This synthetic diff has no Git file header to end a preceding
        // combined diff, so reset its parser state explicitly.
        self.skipping = false;
        self.in_hunk = false;
        self.keep_hunk = false;
        self.type_change = false;
        self.files.push(FileDiff::new(path, FileStatus::Untracked));
        let Ok(metadata) = fs::symlink_metadata(&full) else {
            return;
        };
        if !metadata.is_file() {
            return;
        }
        let size = metadata.len();
        let read = if asked {
            self.untracked_shown
        } else {
            self.untracked_read
        };
        let budget = if asked {
            self.limits.untracked_total.max(self.limits.untracked_bytes)
        } else {
            self.limits.untracked_total
        };
        let room = budget.saturating_sub(read);
        let no_rows = if asked {
            self.kept_shown >= self.limits.shown_total
                || self.kept_shown_bytes >= self.limits.total_bytes
        } else {
            self.kept >= self.limits.total || self.kept_bytes >= self.limits.total_bytes
        };
        let unread = if size > self.limits.untracked_bytes {
            Some(Unread::TooLarge(size))
        } else if no_rows || size > room {
            Some(Unread::Later(size))
        } else {
            None
        };
        if let Some(unread) = unread {
            if let Some(file) = self.files.last_mut() {
                file.unread = Some(unread);
                file.collapsed = matches!(unread, Unread::Later(_));
            }
            return;
        }
        // Read no more than the limit, in case it grew since it was looked at.
        let mut bytes = Vec::new();
        let Ok(opened) = fs::File::open(&full) else {
            return;
        };
        let cap = room.min(self.limits.untracked_bytes);
        if opened
            .take(cap.saturating_add(1))
            .read_to_end(&mut bytes)
            .is_err()
        {
            return;
        }
        let used = if asked {
            &mut self.untracked_shown
        } else {
            &mut self.untracked_read
        };
        *used = used.saturating_add(bytes.len() as u64);
        if bytes.len() as u64 > cap {
            if let Some(file) = self.files.last_mut() {
                file.unread = Some(if cap == self.limits.untracked_bytes {
                    Unread::TooLarge(bytes.len() as u64)
                } else {
                    Unread::Later(bytes.len() as u64)
                });
            }
            return;
        }
        if text::looks_binary(&bytes) {
            if let Some(file) = self.files.last_mut() {
                file.binary = true;
            }
            return;
        }
        // Written as `git diff` writes a new file, byte for byte, so a hunk
        // shown from here can be matched with Git's own when it's staged.
        let lines: Vec<&[u8]> = bytes
            .strip_suffix(b"\n")
            .unwrap_or(&bytes)
            .split(|&b| b == b'\n')
            .collect();
        if bytes.is_empty() {
            return;
        }
        let count = lines.len();
        let header = if count == 1 {
            "@@ -0,0 +1 @@".to_string()
        } else {
            format!("@@ -0,0 +1,{count} @@")
        };
        self.line(header.as_bytes(), false);
        let mut added = Vec::new();
        for line in lines {
            if self.files.last().is_some_and(|f| f.collapsed) {
                // Only counted from here on, as Git's lines are.
                if let Some(file) = self.files.last_mut() {
                    file.additions = count;
                }
                return;
            }
            added.clear();
            added.push(b'+');
            let room = self.limits.line_bytes.saturating_sub(1).min(line.len());
            added.extend_from_slice(&line[..room]);
            let hash = if self.hashing {
                text::fnv1a(text::fnv1a(text::FNV_START, b"+"), line)
            } else {
                0
            };
            self.line_hashed(&added, room < line.len(), hash);
        }
        if !bytes.ends_with(b"\n") {
            self.line(b"\\ No newline at end of file", false);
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

/// The path from `a/x b/x`, as bytes, so any name splits safely. When old
/// and new differ, the later `rename to` or `+++` line corrects it.
fn header_path(rest: &[u8]) -> Option<Vec<u8>> {
    if rest.first() == Some(&b'"') {
        let end = rest.windows(2).position(|w| w == b"\" ")? + 1;
        let new = unquote(rest[end + 1..].trim_ascii());
        return Some(new.strip_prefix(b"b/").unwrap_or(&new).to_vec());
    }
    // `a/P b/P`: the two halves have the same length when the path is unchanged.
    let len = rest.len();
    if len >= 7 && (len - 5).is_multiple_of(2) {
        let half = (len - 5) / 2;
        let (a, b) = (&rest[2..2 + half], &rest[5 + half..]);
        if rest.starts_with(b"a/") && rest[2 + half..].starts_with(b" b/") && a == b {
            return Some(a.to_vec());
        }
    }
    let split = rest.windows(3).rposition(|w| w == b" b/")?;
    Some(rest[split + 3..].to_vec())
}

/// Undoes Git's C-style quoting of unusual paths: `"tab\there"`. The result
/// is the name's bytes, which needn't be UTF-8.
fn unquote(s: &[u8]) -> Vec<u8> {
    let mut s = s;
    while let [rest @ .., b'\t'] = s {
        s = rest;
    }
    let Some(inner) = s.strip_prefix(b"\"").and_then(|s| s.strip_suffix(b"\"")) else {
        return s.to_vec();
    };
    let mut bytes = Vec::new();
    let mut chars = inner.iter().copied().peekable();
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
    bytes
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

    fn p(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    #[test]
    fn parses_unified_diff() {
        let files = parse(SAMPLE);
        assert_eq!(files.len(), 4);

        let sync = &files[0];
        assert_eq!(sync.path, p("src/sync.ts"));
        assert_eq!((sync.additions, sync.deletions), (2, 1));
        let lines = &sync.hunks[0].lines;
        assert_eq!(lines[1].kind, LineKind::Removed);
        assert_eq!(lines[1].old, Some(2));
        assert_eq!(lines[3].new, Some(3));
        assert_eq!(lines[4].old, Some(3));
        assert_eq!(lines[4].new, Some(4));
        assert_eq!(lines[5].kind, LineKind::Note);

        assert_eq!(files[1].status, FileStatus::Renamed);
        assert_eq!(files[1].path, p("new name.txt"));
        assert_eq!(files[1].old_path, Some(p("old name.txt")));

        assert_eq!(files[2].path, p("logo.png"));
        assert!(files[2].binary);
        assert_eq!(files[2].status, FileStatus::Added);

        assert_eq!(files[3].path, p("gone.txt"));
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

    fn summary(files: &[FileDiff]) -> Vec<(PathBuf, usize, bool, usize, usize)> {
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
            .collect()
    }

    #[test]
    fn big_files_are_only_counted_unless_asked_for() {
        let limits = Limits {
            collapse: 20,
            total: 15,
            shown: 25,
            untracked_bytes: 100,
            ..Limits::NONE
        };
        let diff = adding(&[("a", 10), ("big", 30), ("c", 3), ("d", 10)]);
        // `big` is past the total once it has 5 lines, so it collapses and
        // gives them back; `c` fits; `d` runs past the total too.
        assert_eq!(
            summary(&parse_with(&diff, &HashSet::new(), limits)),
            [
                (p("a"), 10, false, 0, 10),
                (p("big"), 0, true, 0, 30),
                (p("c"), 3, false, 0, 3),
                (p("d"), 0, true, 0, 10),
            ]
        );
        // Asked for, `big` keeps all it's allowed and counts the rest.
        let expanded = HashSet::from([p("big")]);
        assert_eq!(
            summary(&parse_with(&diff, &expanded, limits))[1],
            (p("big"), 25, false, 5, 30)
        );
    }

    #[test]
    fn files_asked_for_share_one_budget() {
        let limits = Limits {
            collapse: 5,
            shown: 25,
            shown_total: 30,
            ..Limits::NONE
        };
        let diff = adding(&[("a", 20), ("b", 20)]);
        let expanded = HashSet::from([p("a"), p("b")]);
        // However many are asked for, they hold no more than the budget.
        assert_eq!(
            summary(&parse_with(&diff, &expanded, limits)),
            [(p("a"), 20, false, 0, 20), (p("b"), 10, false, 10, 20)]
        );
    }

    #[test]
    fn long_lines_and_heavy_diffs_are_bounded() {
        // A line is kept only as far as it can be drawn.
        let none = HashSet::new();
        let mut parser = Parser::new(&none, Limits::NONE);
        parser.line(b"diff --git a/min.js b/min.js", false);
        parser.line(b"@@ -1 +1 @@", false);
        parser.line(b"+abc", true);
        let line = &parser.files[0].hunks[0].lines[0];
        assert!(line.cut);
        assert_eq!(line.text, "abc");

        // Past the byte budget, later files collapse even with few lines.
        let limits = Limits {
            total_bytes: 100,
            ..Limits::NONE
        };
        let long = "x".repeat(40);
        let diff = format!(
            "diff --git a/a b/a\n@@ -0,0 +1,2 @@\n+{long}\n+{long}\n\
             diff --git a/b b/b\n@@ -0,0 +1,1 @@\n+short\n"
        );
        let files = parse_with(&diff, &HashSet::new(), limits);
        assert!(!files[0].collapsed && files[1].collapsed);
        assert_eq!((files[0].additions, files[1].additions), (2, 1));
    }

    #[test]
    fn huge_new_files_are_not_read() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("small.txt"), "a\nb\n").unwrap();
        fs::write(dir.path().join("huge.log"), "x\n".repeat(100)).unwrap();
        fs::write(dir.path().join("image.bin"), b"\x89PNG\0\0").unwrap();
        fs::write(dir.path().join("crlf.txt"), "one\r\ntwo\r\n").unwrap();
        fs::write(dir.path().join("later.txt"), "x\n".repeat(40)).unwrap();
        let limits = Limits {
            untracked_bytes: 100,
            untracked_total: 40,
            ..Limits::DEFAULT
        };
        let none = HashSet::new();
        let mut parser = Parser::new(&none, limits);
        for name in [
            "small.txt",
            "huge.log",
            "image.bin",
            "crlf.txt",
            "later.txt",
        ] {
            parser.untracked(dir.path(), name.into());
        }
        let [small, huge, image, crlf, later] = &parser.files[..] else {
            panic!("expected five files");
        };
        assert_eq!((small.additions, small.kept_lines()), (2, 2));
        assert_eq!(small.hunks[0].lines[1].new, Some(2));
        assert_eq!(huge.unread, Some(Unread::TooLarge(200)));
        assert!(huge.hunks.is_empty());
        assert!(image.binary);
        // Lines as Git shows them once the file is added: the `\r` kept.
        assert_eq!(crlf.hunks[0].lines[0].text, "one\r");
        // Past the budget for reading new files, a file waits to be asked
        // for, and asking reads it.
        assert_eq!(later.unread, Some(Unread::Later(80)));
        assert!(later.collapsed);
        let asked = HashSet::from([p("later.txt")]);
        let mut parser = Parser::new(&asked, limits);
        parser.untracked_read = 1000;
        parser.untracked(dir.path(), "later.txt".into());
        assert_eq!(parser.files[0].additions, 40);
    }

    fn line(kind: LineKind, text: &str) -> DiffLine {
        DiffLine {
            kind,
            old: None,
            new: None,
            text: text.into(),
            cut: false,
            emphasis: Vec::new(),
        }
    }

    fn shaded(l: &DiffLine) -> Vec<String> {
        l.emphasis
            .iter()
            .map(|r| l.text[r.clone()].to_string())
            .collect()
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
        emphasize(&mut lines, &mut WordBudget::new());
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
    fn a_last_line_without_a_newline_is_shaded_too() {
        let mut lines = vec![
            line(LineKind::Removed, "export const port = 3000;"),
            line(LineKind::Note, "\\ No newline at end of file"),
            line(LineKind::Added, "export const port = 4000;"),
            line(LineKind::Note, "\\ No newline at end of file"),
        ];
        emphasize(&mut lines, &mut WordBudget::new());
        assert_eq!(shaded(&lines[0]), ["3000"]);
        assert_eq!(shaded(&lines[2]), ["4000"]);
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
        // Windows line endings on disk; Git shows the lines without them.
        fs::write(repo.join("win.py"), "x = 1\r\n").unwrap();
        git(&repo, &["add", "win.py"]);
        git(&repo, &["commit", "-qm", "win"]);
        fs::write(repo.join("win.py"), "x = 1\r\ndef g():\r\n    pass\r\n").unwrap();
        git(&repo, &["config", "core.autocrlf", "true"]);

        let files = collect(&repo, None, &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        let cache = Mutex::new(ColorCache::default());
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
        assert_eq!(files[0].path, p("lib.rs"));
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
        assert_eq!(files[1].path, p("new.py"));
        assert!(names(1, LineKind::Added).contains(&("def".into(), "keyword")));
        assert_eq!(files[2].path, p("win.py"));
        assert!(
            names(2, LineKind::Added).contains(&("def".into(), "keyword")),
            "a file with Windows line endings is coloured too"
        );

        // The old and new files are cached; a second pass highlights
        // nothing again, and keeps them.
        let kept = cache.lock().unwrap().entries.len();
        assert!(kept >= 4, "{kept}");
        let again = syntax_colors(&repo, &files, &cache);
        assert_eq!(again[0], colors[0]);
        assert_eq!(cache.lock().unwrap().entries.len(), kept);
    }

    #[test]
    fn colours_are_kept_by_the_text_read_not_the_id_the_diff_gave() {
        let (_dir, repo) = repo();
        let file = repo.join("lib.rs");
        fs::write(&file, "fn a() {}\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "lib"]);
        let shown = "fn a() {}\nfn b() {}\n";
        fs::write(&file, shown).unwrap();
        let files = collect(&repo, None, &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        assert!(files[0].new_id.is_some());
        let added = |colors: &DiffColors| -> Vec<&'static str> {
            let hunk = &files[0].hunks[0];
            let l = hunk
                .lines
                .iter()
                .position(|line| line.kind == LineKind::Added)
                .unwrap();
            colors[0].as_ref().unwrap()[0][l]
                .iter()
                .map(|(_, ix)| highlight::name(*ix))
                .collect()
        };
        let cache = Mutex::new(ColorCache::default());

        // An agent writes between the diff being read and its colouring,
        // then puts the file back as the diff shows it.
        fs::write(&file, "// fn a() {}\n// fn b() {}\n").unwrap();
        syntax_colors(&repo, &files, &cache);
        fs::write(&file, shown).unwrap();
        let colors = syntax_colors(&repo, &files, &cache);
        assert!(added(&colors).contains(&"keyword"), "{:?}", added(&colors));
    }

    #[test]
    fn unquotes_paths() {
        assert_eq!(unquote(b"\"a\\tb\""), b"a\tb");
        assert_eq!(unquote("\"caf\\303\\251\"".as_bytes()), "café".as_bytes());
        assert_eq!(header_path(b"a/x y b/x y").as_deref(), Some(&b"x y"[..]));
        // Not UTF-8: kept as the bytes on disk.
        assert_eq!(unquote(b"\"\\377x\""), b"\xffx");
    }

    #[test]
    fn a_unicode_rename_is_read_without_slicing_a_character() {
        // The header Git writes for a staged rename of a Japanese name:
        // its halves differ, so no midpoint splits it, and the bytes either
        // side of the would-be middle fall inside a character.
        let diff = "diff --git a/日本語 b/x\n\
                    similarity index 100%\n\
                    rename from 日本語\n\
                    rename to x\n";
        let files = parse(diff);
        assert_eq!(files[0].path, p("x"));
        assert_eq!(files[0].old_path, Some(p("日本語")));

        let (_dir, repo) = repo();
        fs::write(repo.join("日本語"), "hello\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "jp"]);
        git(&repo, &["mv", "日本語", "x"]);
        let files = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        let x = files.iter().find(|f| f.path == p("x")).unwrap();
        assert_eq!(x.status, FileStatus::Renamed);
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

        let changes = collect(&worktree, Some("main"), &HashSet::new(), Limits::DEFAULT).unwrap();
        let files = &changes.files;
        let summary: Vec<_> = files.iter().map(|f| (f.label(), f.status)).collect();
        assert_eq!(
            summary,
            // The CHANGES tree's order: case doesn't sort capitals first.
            [
                ("committed.txt".to_string(), FileStatus::Added),
                ("new.txt".to_string(), FileStatus::Untracked),
                ("README.md".to_string(), FileStatus::Modified),
            ]
        );
        let new = files.iter().find(|f| f.path == p("new.txt")).unwrap();
        assert_eq!(new.additions, 2);
        // The counts say what the review shows.
        assert_eq!(
            git::changed_files(&worktree, Some("main")).unwrap(),
            changes.statuses()
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_became_a_link_is_one_change() {
        let (_dir, repo) = repo();
        fs::write(repo.join("config"), "real\n").unwrap();
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "config"]);
        fs::remove_file(repo.join("config")).unwrap();
        std::os::unix::fs::symlink("README.md", repo.join("config")).unwrap();
        let files = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        let config: Vec<_> = files.iter().filter(|f| f.path == p("config")).collect();
        assert_eq!(config.len(), 1, "{files:?}");
        assert_eq!(config[0].status, FileStatus::Modified);
        assert_eq!((config[0].additions, config[0].deletions), (1, 1));
        assert!(config[0].old_id.is_some() && config[0].new_id.is_some());
    }

    #[test]
    fn a_submodule_is_one_line_whatever_the_users_settings() {
        let (dir, repo) = repo();
        let sub = dir.path().canonicalize().unwrap().join("sub");
        fs::create_dir(&sub).unwrap();
        git(&sub, &["init", "-q"]);
        git(&sub, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(
            &repo,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                sub.to_str().unwrap(),
                "sub",
            ],
        );
        git(&repo, &["commit", "-qm", "sub"]);
        git(
            &repo.join("sub"),
            &["commit", "-q", "--allow-empty", "-m", "two"],
        );
        fs::write(repo.join("README.md"), "changed\n").unwrap();
        for setting in ["log", "diff"] {
            git(&repo, &["config", "diff.submodule", setting]);
            let files = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT)
                .unwrap()
                .files;
            let names: Vec<_> = files.iter().map(|f| f.label()).collect();
            assert_eq!(names, ["README.md", "sub"], "diff.submodule={setting}");
            let readme = &files[0];
            assert_eq!(readme.hunks[0].lines.len(), 2, "diff.submodule={setting}");
        }
    }

    #[test]
    fn reading_changes_never_writes_the_index() {
        let (_dir, repo) = repo();
        let index = repo.join(".git/index");
        // Touched but not changed: a plain `git diff` would refresh the index
        // and write it back, holding index.lock while it does.
        let before = fs::read(&index).unwrap();
        std::thread::sleep(Duration::from_millis(1100));
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        let changes = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT).unwrap();
        assert!(changes.files.is_empty(), "{:?}", changes.files);
        assert!(git::changed_files(&repo, Some("main")).unwrap().is_empty());
        assert_eq!(fs::read(&index).unwrap(), before);
    }

    #[test]
    fn an_edit_staged_then_undone_on_disk_still_shows() {
        let (_dir, repo) = repo();
        fs::write(repo.join("README.md"), "staged\n").unwrap();
        git(&repo, &["add", "README.md"]);
        fs::write(repo.join("README.md"), "hello\n").unwrap();
        let files = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].status, FileStatus::Staged);
        assert_eq!(
            git::changed_files(&repo, Some("main")).unwrap()[&p("README.md")],
            FileStatus::Staged
        );
    }

    #[test]
    fn a_base_that_is_gone_is_said() {
        let (_dir, repo) = repo();
        fs::write(repo.join("README.md"), "changed\n").unwrap();
        let changes = collect(
            &repo,
            Some("origin/master"),
            &HashSet::new(),
            Limits::DEFAULT,
        )
        .unwrap();
        assert_eq!(changes.compared.point, git::resolve(&repo, "HEAD").unwrap());
        let problem = changes.compared.problem.unwrap();
        assert!(problem.contains("There's no origin/master"), "{problem}");
        assert_eq!(changes.files.len(), 1);
    }

    #[test]
    fn a_staged_removal_and_untracked_replacement_share_one_entry() {
        let (_dir, repo) = repo();
        git(&repo, &["rm", "-q", "--cached", "README.md"]);
        let changes = collect(&repo, None, &HashSet::new(), Limits::DEFAULT).unwrap();
        assert_eq!(changes.files.len(), 1);
        let file = &changes.files[0];
        assert_eq!(file.status, FileStatus::StagedRemoval);
        assert!(file.additions > 0 && file.deletions > 0);
        assert_eq!(changes.statuses(), git::changed_files(&repo, None).unwrap());
    }

    #[test]
    fn expanded_files_share_their_byte_budget() {
        let limits = Limits {
            total_bytes: 100,
            ..Limits::NONE
        };
        let line = "x".repeat(50);
        let diff = format!(
            "diff --git a/a b/a\n@@ -0,0 +1,1 @@\n+{line}\n\
             diff --git a/b b/b\n@@ -0,0 +1,1 @@\n+{line}\n"
        );
        let expanded = HashSet::from([p("a"), p("b")]);
        let mut parser = Parser::new(&expanded, limits);
        for line in diff.lines() {
            parser.line(line.as_bytes(), false);
        }
        assert!(parser.kept_shown_bytes <= limits.total_bytes);
        assert_eq!(parser.files[0].kept, 1);
        assert_eq!(parser.files[1].kept, 0);
        assert_eq!(parser.files[1].hidden_lines, 1);
    }

    #[test]
    fn a_repository_without_commits_shows_everything_on_disk() {
        for format in ["sha1", "sha256"] {
            let dir = tempfile::tempdir().unwrap();
            let repo = dir.path().canonicalize().unwrap();
            git(&repo, &["init", "-q", &format!("--object-format={format}")]);
            fs::write(repo.join("staged.txt"), "one\n").unwrap();
            git(&repo, &["add", "."]);
            // Edited again after staging: the review shows the file on disk.
            fs::write(repo.join("staged.txt"), "one\ntwo\n").unwrap();
            fs::write(repo.join("new.txt"), "x\n").unwrap();
            let files = collect(&repo, Some("main"), &HashSet::new(), Limits::DEFAULT)
                .unwrap()
                .files;
            let summary: Vec<_> = files
                .iter()
                .map(|f| (f.label(), f.status, f.additions))
                .collect();
            assert_eq!(
                summary,
                [
                    ("new.txt".to_string(), FileStatus::Untracked, 1),
                    ("staged.txt".to_string(), FileStatus::Added, 2),
                ],
                "{format}"
            );
            assert_eq!(git::changed_files(&repo, Some("main")).unwrap().len(), 2);
        }
    }

    #[cfg(unix)]
    #[test]
    fn names_that_are_not_utf8_stay_apart() {
        use std::ffi::OsStr;
        use std::os::unix::ffi::OsStrExt;
        let (_dir, repo) = repo();
        let names = [
            OsStr::from_bytes(b"caf\xe9.txt"),
            OsStr::from_bytes(b"caf\xea.txt"),
        ];
        for name in names {
            // Some filesystems (APFS) refuse names that aren't UTF-8.
            if fs::write(repo.join(name), "x\n").is_err() {
                return;
            }
        }
        git(&repo, &["add", "."]);
        git(&repo, &["commit", "-qm", "latin1"]);
        for name in names {
            fs::write(repo.join(name), "y\n").unwrap();
        }
        let files = collect(&repo, Some("HEAD~1"), &HashSet::new(), Limits::DEFAULT)
            .unwrap()
            .files;
        let paths: HashSet<_> = files.iter().map(|f| f.path.as_os_str()).collect();
        assert!(
            paths.contains(names[0]) && paths.contains(names[1]),
            "{files:?}"
        );
    }
}
