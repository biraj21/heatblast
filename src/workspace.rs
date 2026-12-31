//! The main window: projects and worktrees on the left; the selected
//! worktree's tabs in the middle (terminals, files being edited, the diff);
//! its changes or files on the right.
//!
//! State lives in three places, on purpose:
//! - `Config`: what you chose (projects, shared files), saved to disk.
//! - `Project::worktrees`: what Git says exists, re-read when the files or
//!   Git's own state change (see `watch.rs`), and every 30 seconds in case a
//!   change was missed.
//! - `Session`: live things per worktree (its tabs, the loaded diff). These
//!   are keyed by folder path and outlive the view, so switching worktrees
//!   never stops an agent or loses an edit.

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::future::Future;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, PoisonError, TryLockError};
use std::time::{Duration, Instant};

use futures::StreamExt as _;
use futures::channel::oneshot;

use gpui::{
    AnyElement, App, AppContext as _, AsyncWindowContext, Bounds, Context, CursorStyle,
    DragMoveEvent, Entity, FocusHandle, Focusable, Hsla, PathPromptOptions, Pixels, PromptLevel,
    ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, WeakEntity, Window,
    actions, div, prelude::*, px, uniform_list,
};
use gpui_component::Disableable as _;
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::checkbox::Checkbox;
use gpui_component::input::{InputEvent, Textarea, TextareaState};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_component::select::{Select, SelectEvent, SelectState};

use crate::change_tree::{self, ChangeRow};
use crate::config::{Config, Panel, ProjectConfig, Sidebar};
use crate::diff::{self, FileDiff, FileStatus, LineKind};
use crate::editor::{EditorEvent, FileEditor};
use crate::file_icons;
use crate::file_ops;
use crate::file_search::{FileList, FileSearch, FileSearchEvent};
use crate::file_tree::{FileTree, NewEntry, TreeEvent, tree_chevron, tree_row};
use crate::find_in_files::{FindEvent, FindPanel};
use crate::git::{self, WorktreeEntry};
use crate::highlight;
use crate::history::{self, History};
use crate::icons::Icon;
use crate::refresh::{self, Job, Load, Turn};
use crate::scm;
use crate::shared_files::{self, ShareMode, SharedFile};
use crate::terminal::{self, TerminalEvent, TerminalView};
use crate::text_input::{FocusNext, FocusPrev, TextInput, TextInputEvent};
use crate::theme;
use crate::truncated;
use crate::updates;
use crate::watch::{self, Change, FileWatcher, Places, WatchEvent};
use crate::worktree_include;

use split::{Place, Side};

actions!(
    heatblast,
    [
        Quit,
        AddProject,
        NewWorktree,
        NewTerminal,
        CloseTab,
        NextTab,
        PreviousTab,
        MoveTabAcross,
        FocusLeftPane,
        FocusRightPane,
        NextWorktree,
        PreviousWorktree,
        ShowChanges,
        ShowFiles,
        ShowHistory,
        ShowSettings,
        GoToFile,
        FindInFiles,
        Refresh,
        ToggleLeftSidebar,
        ToggleRightSidebar,
        Minimize,
        Zoom,
    ]
);

/// Shows the tab at this position, from 0. Past the end means the last one,
/// so Cmd-9 always shows the last tab, as in other editors.
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = heatblast, no_json)]
pub struct ActivateTab(pub usize);

/// The centre never gets narrower than this when a sidebar is dragged, or
/// when the window is made narrower with the sidebars open. Two panes get
/// more ([`Workspace::centre_min_width`]).
const CENTRE_MIN_WIDTH: f32 = 320.;

/// Everything is re-read this often, in case the file watcher missed
/// something. Normally changes arrive within a fraction of a second.
const POLL_EVERY: Duration = Duration::from_secs(30);
/// File events are gathered until none arrive for this long...
const SETTLE: Duration = Duration::from_millis(200);
/// ...but no longer than this, so a constant stream still shows up.
const SETTLE_AT_MOST: Duration = Duration::from_secs(1);

struct Project {
    kind: ProjectKind,
    root: PathBuf,
    name: SharedString,
    expanded: bool,
    worktrees: Vec<Worktree>,
    error: Option<SharedString>,
    loaded: bool,
}

enum ProjectKind {
    /// A plain folder, not a repository: it's here for its terminals and
    /// files, and has no changes or history. Its one worktree is itself.
    Folder {
        /// The GitHub user or organisation it was put under.
        owner: Option<String>,
    },
    Repo(Repo),
}

/// What only a repository has.
#[derive(Default)]
struct Repo {
    reflogs: Arc<Mutex<git::Reflogs>>,
    base: Option<String>,
    /// The shared `.git` folder, watched for Git's own changes.
    git_dir: Option<PathBuf>,
    origin: Origin,
    /// Worktrees made here that Git may not list yet, already open in a
    /// tab: removing the project closes them too.
    made: Vec<PathBuf>,
}

/// Whose a project is, from its remote `origin`.
#[derive(Clone, Default)]
struct Origin {
    /// Its GitHub user or organisation, if that's where it is.
    owner: Option<String>,
    /// When Git's config was last changed as this was read, as only then
    /// does it need reading again.
    config_changed: Option<std::time::SystemTime>,
}

impl Origin {
    fn read(self, root: &Path, git_dir: Option<&Path>) -> Self {
        let config_changed = git_dir
            .and_then(|dir| std::fs::metadata(dir.join("config")).ok())
            .and_then(|info| info.modified().ok());
        if config_changed.is_some() && config_changed == self.config_changed {
            return self;
        }
        Self {
            owner: git::origin_url(root)
                .and_then(|url| crate::avatars::github_owner(&url, crate::avatars::ssh_host)),
            config_changed,
        }
    }
}

struct Worktree {
    entry: WorktreeEntry,
    /// The branch it's compared with: the one it was made from.
    base: git::WorktreeBase,
    /// Files changed since the base branch, if Git could tell.
    files: Option<Arc<BTreeMap<PathBuf, FileStatus>>>,
    /// Git no longer lists it (removed or moved from a terminal), but it
    /// still has tabs, so it keeps a row to reach them until they're closed.
    gone: bool,
}

impl Worktree {
    /// Whether it's a worktree to read, watch and share files into: Git
    /// lists it and its folder is there.
    fn is_live(&self) -> bool {
        !self.entry.prunable && !self.gone
    }

    fn changes(&self) -> Option<usize> {
        self.files.as_ref().map(|files| files.len())
    }
}

/// One tab in the middle.
#[derive(Clone)]
enum Item {
    /// Numbered in the order opened, for its name until the shell sets one.
    Terminal {
        view: Entity<TerminalView>,
        number: usize,
    },
    Editor(Entity<FileEditor>),
    /// The uncommitted changes, Staged then not: the Changes tab. At most
    /// one per worktree.
    Local,
    /// Everything changed since the branch it was made from, committed or
    /// not: the review. At most one per worktree.
    Since,
}

/// Which of a worktree's two reviews.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Review {
    /// What isn't committed, Staged and not.
    Local,
    /// Everything since the branch it was made from.
    Since,
}

impl Item {
    /// Whether two tabs are the same one.
    fn is(&self, other: &Item) -> bool {
        match (self, other) {
            (Item::Terminal { view: a, .. }, Item::Terminal { view: b, .. }) => a == b,
            (Item::Editor(a), Item::Editor(b)) => a == b,
            (Item::Local, Item::Local) | (Item::Since, Item::Since) => true,
            _ => false,
        }
    }

    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            Item::Terminal { view, .. } => Some(view.read(cx).focus_handle(cx)),
            Item::Editor(editor) => Some(editor.read(cx).focus_handle(cx)),
            Item::Local | Item::Since => None,
        }
    }
}

struct Session {
    items: Vec<Item>,
    /// The tab shown, an index into `items` while there are any. With two
    /// panes, the one in the pane used last.
    active: usize,
    /// Set while two of the tabs are shown side by side.
    split: Option<split::Split>,
    /// A terminal is starting for a pane of its own, so asking again
    /// meanwhile doesn't start another.
    splitting: bool,
    terminals_opened: usize,
    tab_scroll: split::TabScroll,
    /// When you last looked at this worktree, for the "needs you" dot.
    seen_at: Instant,
    bell: bool,
    /// The review since the branch it was made from.
    diff: DiffState,
    /// The uncommitted changes, for the Changes tab and the panel.
    local: DiffState,
    scm: scm_panel::ScmState,
    /// Made when the worktree is first shown with the files panel open.
    tree: Option<(Entity<FileTree>, Subscription)>,
    /// The tree may be out of date (a refresh or new ignore rules while it
    /// wasn't on screen), so it's read again when next shown.
    tree_stale: bool,
    history: History,
    /// The Search panel, made when it's first shown for the worktree.
    find: Option<(Entity<FindPanel>, Subscription)>,
    /// The commit message being written, kept while you look elsewhere.
    /// Made when the worktree is first shown, as it needs the window.
    commit_box: Option<(Entity<TextareaState>, Subscription)>,
    /// A commit is queued or under way.
    committing: bool,
    /// The message of a commit just made, to clear from the box once it's
    /// next drawn (that needs the window), unless it's been changed since.
    commit_clear: Option<String>,
    /// The worktree's files for Go to File, as last read, and whether one
    /// may have come or gone since. A stale list is still shown while the
    /// newer one is read.
    search_files: Option<Arc<FileList>>,
    search_stale: bool,
    /// The read under way, by number, so an older one can't replace it.
    search_reading: Option<u64>,
    /// Whether its saved terminals were looked for, and brought back if it
    /// had any. Until then this copy of Heatblast leaves its file alone.
    restore_checked: bool,
}

impl Session {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            active: 0,
            split: None,
            splitting: false,
            terminals_opened: 0,
            tab_scroll: split::TabScroll::default(),
            seen_at: Instant::now(),
            bell: false,
            diff: DiffState::default(),
            local: DiffState::default(),
            scm: scm_panel::ScmState::default(),
            tree: None,
            tree_stale: false,
            history: History::default(),
            find: None,
            commit_box: None,
            committing: false,
            commit_clear: None,
            search_files: None,
            search_stale: true,
            search_reading: None,
            restore_checked: false,
        }
    }

    fn terminals(&self) -> impl Iterator<Item = &Entity<TerminalView>> {
        self.items.iter().filter_map(|item| match item {
            Item::Terminal { view, .. } => Some(view),
            _ => None,
        })
    }

    fn editors(&self) -> impl Iterator<Item = &Entity<FileEditor>> {
        self.items.iter().filter_map(|item| match item {
            Item::Editor(editor) => Some(editor),
            _ => None,
        })
    }

    /// The tab the keyboard goes to: the one shown, or with two panes the
    /// one in the pane used last.
    fn active_item(&self) -> Option<&Item> {
        self.items.get(self.active)
    }

    fn showing_changes(&self) -> bool {
        self.shown_items()
            .any(|item| matches!(item, Item::Local | Item::Since))
    }

    fn review(&self, review: Review) -> &DiffState {
        match review {
            Review::Local => &self.local,
            Review::Since => &self.diff,
        }
    }

    fn review_mut(&mut self, review: Review) -> &mut DiffState {
        match review {
            Review::Local => &mut self.local,
            Review::Since => &mut self.diff,
        }
    }

    fn dirty_editors(&self, cx: &App) -> Vec<Entity<FileEditor>> {
        self.editors()
            .filter(|e| e.read(cx).is_dirty())
            .cloned()
            .collect()
    }
}

/// A tab being dragged to a new place.
struct DraggedTab {
    worktree: PathBuf,
    item: Item,
    title: SharedString,
    /// Ends the drag on Escape, which would otherwise reach the terminal
    /// and interrupt an agent. Dropped with the drag, so Escape is only
    /// taken while there's one.
    escape: std::cell::OnceCell<Subscription>,
}

/// Where in the rows of tabs one was dropped.
enum DropOnto {
    Tab(Item),
    End(Side),
}

/// What's under the mouse while a tab is dragged: its title.
struct TabLabel(SharedString);

impl Render for TabLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(theme::selected())
            .text_color(theme::text())
            .text_sm()
            .child(self.0.clone())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Edge {
    Left,
    Right,
}

/// A sidebar edge being dragged to resize it.
struct DraggedEdge(Edge);

/// Dragging an edge shows nothing under the pointer.
struct NoPreview;

impl Render for NoPreview {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        gpui::Empty
    }
}

impl DiffState {
    /// What to show instead of the files when there are none to show, and
    /// whether it's an error.
    fn placeholder(&self, review: Review) -> Option<(SharedString, bool)> {
        match &self.load {
            Load::Failed(error) => return Some((error.clone(), true)),
            Load::Never => return Some(("Loading changes…".into(), false)),
            Load::Done => {}
        }
        if !self.files.is_empty() {
            return None;
        }
        if review == Review::Local {
            return Some(("No uncommitted changes.".into(), false));
        }
        let text = match &self.problem {
            Some(problem) => format!("No changes since {}. {problem}", self.since()),
            None => format!("No changes since {}.", self.since()),
        };
        Some((text.into(), false))
    }

    /// Lets go of what was read, keeping the place it was scrolled to:
    /// for a worktree no longer shown, whose diff can hold up to 100,000
    /// lines. Showing it again reads it again, as it does anyway.
    fn unload(&mut self) {
        if self.load == Load::Never {
            return;
        }
        self.parked = scroll_anchor(self).or(self.parked.take());
        self.files = Arc::default();
        // It counts files at the start of `files`, so it goes with them.
        self.staged = 0;
        self.colors = Arc::default();
        self.rows = Rc::default();
        self.file_rows = Vec::new();
        self.scroll.reset(0);
        self.load = Load::Never;
        // Colours on their way are for what was let go.
        self.generation += 1;
    }

    /// What the changes are since, in words.
    fn since(&self) -> &str {
        match (&self.problem, &self.base) {
            (None, Some(base)) => base,
            _ => "the last commit",
        }
    }
}

#[derive(Default)]
struct DiffState {
    files: Arc<Vec<FileDiff>>,
    /// Syntax colours, which arrive after the diff itself.
    colors: Arc<diff::DiffColors>,
    /// Which load `files` came from, so colours for an older one are dropped.
    generation: u64,
    /// Each file's syntax colours by blob id, so reloads only highlight what
    /// changed.
    color_cache: Arc<Mutex<diff::ColorCache>>,
    rows: Rc<Vec<Row>>,
    /// The row where each file starts, for jumping to it.
    file_rows: Vec<usize>,
    load: Load,
    /// The read under way. The review since the base has it for both, as
    /// they're read together.
    reading: Turn,
    scroll: DiffScroll,
    base: Option<String>,
    /// Why the changes aren't since the base, when they can't be.
    problem: Option<String>,
    /// Big files the person asked to see.
    expanded: HashSet<PathBuf>,
    /// In the Changes tab, how many of `files` are staged: they come first.
    staged: usize,
    /// A file to scroll to once the diff has loaded, and in the Changes
    /// tab whether it's the staged one.
    reveal: Option<(PathBuf, bool)>,
    /// The file last picked in the panel, as in `reveal`: its header is
    /// marked, since one near the end can't be scrolled to the top.
    picked_file: Option<(PathBuf, bool)>,
    coloring: Turn,
    /// Where it was scrolled to when it was put away, to go back to once
    /// it's read again.
    parked: Option<ScrollAnchor>,
}

/// Where the diff's list is scrolled to, and the heights of the rows drawn so
/// far: a line too long for the window takes several rows' height.
struct DiffScroll(gpui::ListState);

impl Default for DiffScroll {
    fn default() -> Self {
        // Rows are measured this far past those on screen. The list can't
        // scroll past what it has measured, so it's more than one swipe of
        // the trackpad moves between two frames.
        const AHEAD: gpui::Pixels = px(500.);
        Self(gpui::ListState::new(0, gpui::ListAlignment::Top, AHEAD))
    }
}

impl std::ops::Deref for DiffScroll {
    type Target = gpui::ListState;
    fn deref(&self) -> &gpui::ListState {
        &self.0
    }
}

/// Where the diff is scrolled to: a file and a row of it.
struct ScrollAnchor {
    staged: bool,
    file: PathBuf,
    row: usize,
    /// The row in the whole diff, and how far into it.
    top: gpui::ListOffset,
}

/// Where the diff on screen is scrolled to, so a reload that adds or drops
/// rows above keeps the same lines in view. None at the top.
fn scroll_anchor(diff: &DiffState) -> Option<ScrollAnchor> {
    let top = diff.scroll.logical_scroll_top();
    let rows = diff.rows.len();
    if rows == 0 || (top.item_ix == 0 && top.offset_in_item <= px(0.)) {
        return None;
    }
    let ix = top.item_ix.min(rows - 1);
    let file = row_file(&diff.rows[ix]);
    let start = *diff.file_rows.get(file)?;
    Some(ScrollAnchor {
        staged: file < diff.staged,
        file: diff.files.get(file)?.path.clone(),
        row: ix.saturating_sub(start),
        top,
    })
}

fn anchored_file(diff: &DiffState, anchor: &ScrollAnchor) -> Option<usize> {
    let split = diff.staged.min(diff.files.len());
    let range = if anchor.staged {
        0..split
    } else {
        split..diff.files.len()
    };
    range
        .into_iter()
        .find(|&i| diff.files[i].path == anchor.file)
        .or_else(|| diff.files.iter().position(|f| f.path == anchor.file))
}

/// Scrolls the reloaded diff back to `anchor`'s file and row in it, as
/// near as it still has. With the file gone, to as many rows down.
fn restore_anchor(diff: &DiffState, anchor: ScrollAnchor) {
    let mut top = anchor.top;
    if let Some(file) = anchored_file(diff, &anchor) {
        let start = diff.file_rows[file];
        let end = diff
            .file_rows
            .get(file + 1)
            .copied()
            .unwrap_or(diff.rows.len());
        top.item_ix = (start + anchor.row).min(end.saturating_sub(1));
    }
    diff.scroll.scroll_to(top);
}

/// The file a diff row belongs to.
fn row_file(row: &Row) -> usize {
    match row {
        Row::File(f)
        | Row::Note(f)
        | Row::Hidden(f)
        | Row::Hunk(f, _)
        | Row::Line(f, _, _)
        | Row::Section(_, f) => *f,
    }
}

/// One line of the diff view. Rows point into `DiffState::files` rather than
/// copying it, as a big diff has hundreds of thousands of them.
enum Row {
    /// The Changes tab's Staged or Changes heading, before its first file.
    Section(scm::Section, usize),
    /// Room for a file's header, which [`Workspace::render_file_headers`]
    /// draws.
    File(usize),
    /// Why a file's lines aren't shown: binary, too large, or collapsed.
    Note(usize),
    Hunk(usize, usize),
    Line(usize, usize, usize),
    /// How many lines past the limit a file shown on request has.
    Hidden(usize),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Dot {
    None,
    Idle,
    Working,
    NeedsYou,
}

enum Modal {
    NewWorktree {
        project: PathBuf,
        input: Entity<TextInput>,
        /// The branch a new branch starts from, picked from a dropdown.
        start: Entity<BranchSelect>,
        /// To tell a new branch from an existing one. `None` until loaded,
        /// which says nothing, not "no remotes".
        refs: Option<Refs>,
        /// Where the worktree would go, worked out when the name changes
        /// rather than on every frame: finding a free folder looks at disk.
        target: Option<PathBuf>,
        /// Whether to fetch what it starts from first, so it starts from
        /// the latest on the remote. On unless unchecked.
        fetch: bool,
        /// Held while the dialog is open. Making the worktree checks it
        /// after fetching, so closing the dialog during a slow fetch
        /// cancels it instead of making the worktree anyway.
        open: Arc<()>,
        error: Option<SharedString>,
        busy: bool,
    },
    Settings {
        project: PathBuf,
        input: Entity<TextInput>,
        /// The base branch, picked from the same dropdown as a new
        /// worktree's start; empty while it's detected.
        base: Entity<BranchSelect>,
        focus: FocusHandle,
        /// The patterns in the project's `.worktreeinclude`, read when the
        /// dialog opened: `None` without one.
        include: Result<Option<Vec<String>>, SharedString>,
        error: Option<SharedString>,
        note: Option<SharedString>,
        /// A file that is no longer shared but still linked in these
        /// worktrees, with the offer to remove the links.
        unlink: Option<(String, Vec<PathBuf>)>,
        scroll: gpui::ScrollHandle,
    },
    /// The app's own settings, in a small menu over its button.
    AppSettings {
        focus: FocusHandle,
        /// The one the arrow keys or the mouse are on, themes first.
        row: usize,
    },
    /// Asks before a worktree is deleted, and whether its branch goes too.
    DeleteWorktree {
        label: String,
        /// Its folder, as shown.
        folder: String,
        /// Files Git ignores that only this worktree has.
        ignored: Vec<String>,
        /// What stops, closes or is lost with it, a sentence each.
        stops: Vec<String>,
        /// Its branch, or `None` without one to delete (a detached HEAD).
        branch: Option<git::BranchTip>,
        /// Off unless checked.
        delete_branch: bool,
        /// Told `delete_branch` when Delete is chosen. However else the
        /// dialog closes, this goes with it, and that means Cancel.
        answer: oneshot::Sender<bool>,
        focus: FocusHandle,
        scroll: gpui::ScrollHandle,
    },
    /// Worktrees and branches, to pick and delete.
    CleanUp(clean_up::CleanUp),
    /// A plain folder being added, and which of its repositories with it.
    AddFolder(folders::AddFolder),
    /// Go to File, in the selected worktree.
    GoToFile {
        worktree: PathBuf,
        search: Entity<FileSearch>,
    },
}

/// What a name typed in the file tree makes.
#[derive(Clone, Debug, PartialEq, Eq)]
enum NameAction {
    New(NewEntry),
    /// Renames this, relative to the worktree.
    Rename(PathBuf),
}

struct Notice {
    text: SharedString,
    is_error: bool,
    /// A command that does what failed, to paste in a terminal.
    command: Option<SharedString>,
}

pub struct Workspace {
    config_path: PathBuf,
    config: Config,
    /// Set when the config file couldn't be read, so it is never overwritten.
    config_broken: bool,
    /// The config as last read or saved, to merge with another copy's.
    config_base: Config,
    config_save: Turn,
    config_written: Arc<Mutex<Written>>,
    /// When quitting stops waiting for the config, once it's begun.
    quit_by: Option<Instant>,
    config_waiters: Vec<oneshot::Sender<bool>>,
    projects: Vec<Project>,
    avatars: project_avatars::Avatars,
    selected: Option<PathBuf>,
    sessions: HashMap<PathBuf, Session>,
    pushing: HashSet<PathBuf>,
    /// Worktrees Git is deleting. They aren't re-read meanwhile: a folder
    /// half deleted reads as hundreds of deleted files.
    deleting: HashSet<PathBuf>,
    /// Worktrees Delete was chosen for, from the first check until they're
    /// gone or it's called off: choosing it again meanwhile does nothing.
    /// [`Self::remove_worktree`] adds and removes each.
    removing: HashSet<PathBuf>,
    /// Where new worktrees go: `~/heatblast/workspaces`.
    worktrees_home: PathBuf,
    /// Labels cut off when last drawn, to give them a tooltip.
    cut_labels: truncated::Cut,
    /// Where the list of projects is scrolled to, and where each one is.
    sidebar_scroll: gpui::ScrollHandle,
    /// The same for the list not shown: the starred worktrees or them all.
    other_scroll: gpui::ScrollHandle,
    /// Projects folded while only starred worktrees are listed.
    starred_folded: HashSet<PathBuf>,
    /// The worktree whose options menu is open, so its button stays shown.
    worktree_menu: Option<PathBuf>,
    /// The worktree whose name is being typed, if one is.
    renaming: Option<rename::Renaming>,
    /// While one of the tabs is dragged.
    tab_drag: Option<split::TabDrag>,
    /// Where the shown tabs' content was last drawn in the window.
    content_bounds: Rc<Cell<Bounds<Pixels>>>,
    modal: Option<Modal>,
    /// Counts dialogs opened, so a task started by one never changes
    /// another opened since.
    modal_id: u64,
    notice: Option<Notice>,
    /// The notice text just copied, so its button shows a tick for a moment.
    notice_copied: Option<SharedString>,
    focus_handle: FocusHandle,
    quit_confirmed: bool,
    queue: refresh::Queue,
    /// Why each waiting worktree refresh was asked for: the files that
    /// changed, which may all turn out to be ignored, or `None` for "just
    /// refresh".
    triggers: HashMap<PathBuf, Option<Vec<PathBuf>>>,
    /// Folders Git ignores, per worktree, so changes inside them (builds in
    /// `target/`, installs in `node_modules/`) are dropped without asking Git
    /// again.
    ignored_dirs: HashMap<PathBuf, HashSet<PathBuf>>,
    /// Bumped each time `ignored_dirs` is cleared, so a job that started
    /// before, with the old rules, can't put back what was cleared.
    ignored_epoch: u64,
    next_search_read: u64,
    places: Places,
    watcher: FileWatcher,
    watch_failed: bool,
    /// What the status dots showed when last checked, so the window is
    /// drawn again only when one changes.
    activity: u64,
    /// Each worktree's terminals, as saved and to save.
    saves: restore::Saves,
    /// What each terminal runs, and agents' sessions.
    agent_watch: agent_watch::AgentWatch,
    /// How many times a worktree's changes were read, for tests.
    #[cfg(test)]
    worktree_loads: usize,
    _ticker: Task<()>,
    _watching: Task<()>,
}

impl Workspace {
    pub fn new(config_path: PathBuf, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (config, config_broken, notice) = match Config::load(&config_path) {
            Ok(config) if config.is_newer() => (
                config,
                true,
                Some(Notice {
                    text: format!(
                        "{} was saved by a newer Heatblast. Changes here won't be saved, so \
                         nothing it keeps is lost.",
                        crate::paths::display(&config_path)
                    )
                    .into(),
                    is_error: true,
                    command: None,
                }),
            ),
            Ok(config) => (config, false, None),
            Err(error) => (
                Config::default(),
                true,
                Some(Notice {
                    text: format!("{error:#}").into(),
                    is_error: true,
                    command: None,
                }),
            ),
        };
        let projects = config
            .projects
            .iter()
            .map(|p| Project::new(p.path.clone(), !p.collapsed, p.owner.clone()))
            .chain(
                config
                    .folders
                    .iter()
                    .filter(|f| config.project(&f.path).is_none())
                    .map(Project::folder),
            )
            .collect();

        // One timer keeps the status dots current, as terminals go quiet, and
        // re-reads everything now and then. It draws the window only when a
        // dot changes, so an idle window isn't drawn every second.
        let ticker = cx.spawn(async move |this, cx| {
            let mut last_poll = Instant::now();
            let mut last_save = Instant::now();
            let mut last_watch = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let poll = last_poll.elapsed() >= POLL_EVERY;
                if poll {
                    last_poll = Instant::now();
                }
                let save = last_save.elapsed() >= restore::SAVE_EVERY;
                if save {
                    last_save = Instant::now();
                }
                let watch = last_watch.elapsed() >= agent_watch::WATCH_EVERY;
                if watch {
                    last_watch = Instant::now();
                }
                let alive = this.update(cx, |this, cx| {
                    this.copy_terminal_lines(cx);
                    if watch {
                        this.watch_agents(cx);
                    }
                    if save {
                        this.save_terminals(false, cx);
                    }
                    if poll {
                        // Without a watcher, the poll is all that notices
                        // files coming and going.
                        if this.watch_failed {
                            this.reload_all_trees(cx);
                            this.invalidate_history(None, cx);
                        }
                        this.refresh_all(cx);
                    }
                    let activity = this.activity(cx);
                    if activity != this.activity {
                        this.activity = activity;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let (events_tx, mut events) = futures::channel::mpsc::unbounded();
        let (watcher, watch_error) = FileWatcher::new(events_tx);
        let watching = cx.spawn(async move |this, cx| {
            while let Some(first) = events.next().await {
                let mut batch = vec![first];
                let started = Instant::now();
                loop {
                    cx.background_executor().timer(SETTLE).await;
                    let mut more = false;
                    while let Ok(event) = events.try_recv() {
                        batch.push(event);
                        more = true;
                    }
                    if !more || started.elapsed() >= SETTLE_AT_MOST {
                        break;
                    }
                }
                if this
                    .update(cx, |this, cx| this.files_changed(batch, cx))
                    .is_err()
                {
                    break;
                }
            }
        });

        let this = cx.entity().downgrade();
        // Closing the window quits, so it asks the same.
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.confirm_quit(window, cx))
                .unwrap_or(true)
        });

        // A quit that skipped `confirm_quit` still saves everything.
        cx.on_app_quit(|this, cx| {
            this.save_before_quit(cx);
            async {}
        })
        .detach();

        // GPUI sends a key to the focused view and up through what holds
        // it, but only if that view was drawn in the last frame; otherwise
        // only to the window's root, above this view's actions. So when the
        // view with the keyboard goes (a panel switched, a sidebar hidden,
        // a tab closed), Cmd-W, Cmd-T, Cmd-Q and the rest would do nothing,
        // or skip the question before quitting. Give the keyboard back.
        cx.on_focus_lost(window, |this, window, cx| {
            window.focus(&this.fallback_focus(cx), cx);
        })
        .detach();

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let saves = restore::Saves::new(&config_path);

        // Tests make worktrees beside their own config, never in ~.
        let worktrees_home = if cfg!(test) {
            config_path.with_file_name("worktrees")
        } else {
            git::worktrees_home()
        };
        let mut workspace = Self {
            config_path,
            config_base: config.clone(),
            config_save: Turn::Idle,
            config_written: Default::default(),
            quit_by: None,
            config_waiters: Vec::new(),
            config,
            config_broken,
            projects,
            selected: None,
            sessions: HashMap::new(),
            pushing: HashSet::new(),
            deleting: HashSet::new(),
            removing: HashSet::new(),
            worktrees_home,
            worktree_menu: None,
            renaming: None,
            cut_labels: Default::default(),
            sidebar_scroll: gpui::ScrollHandle::new(),
            other_scroll: gpui::ScrollHandle::new(),
            starred_folded: HashSet::new(),
            tab_drag: None,
            content_bounds: Rc::default(),
            modal: None,
            modal_id: 0,
            notice,
            notice_copied: None,
            focus_handle,
            quit_confirmed: false,
            queue: refresh::Queue::new(refresh::default_limit()),
            avatars: project_avatars::Avatars::new(),
            triggers: HashMap::new(),
            ignored_dirs: HashMap::new(),
            ignored_epoch: 0,
            next_search_read: 0,
            places: Places::default(),
            watcher,
            watch_failed: false,
            activity: 0,
            saves,
            agent_watch: Default::default(),
            #[cfg(test)]
            worktree_loads: 0,
            _ticker: ticker,
            _watching: watching,
        };
        workspace.apply_appearance(cx);
        if let Some(error) = watch_error {
            workspace.watch_failed(&error);
        }
        cx.spawn(async move |this, cx| {
            let checked = cx.background_spawn(async { git::check_version() }).await;
            if let Err(message) = checked {
                let _ = this.update(cx, |this, cx| {
                    this.show_error(message);
                    cx.notify();
                });
            }
        })
        .detach();
        // A save that wrote a file in place keeps its old contents until
        // it's done. One left over means Heatblast stopped mid-save, and the
        // file may be cut short: say where the old contents are. (Tests
        // share one recovery folder, so they skip this.)
        if !cfg!(test) {
            cx.spawn(async move |this, cx| {
                let left = cx
                    .background_spawn(async { crate::safe_write::leftover_recoveries() })
                    .await;
                if left.is_empty() {
                    return;
                }
                let _ = this.update(cx, |this, cx| {
                    let names: Vec<String> = left
                        .iter()
                        .filter_map(|copy| copy.file_name())
                        .map(|name| name.to_string_lossy().into_owned())
                        .collect();
                    // `recovery/`, or where they went if it couldn't be
                    // written: each is in a folder of its own there.
                    let mut folders: Vec<String> = left
                        .iter()
                        .filter_map(|copy| copy.parent()?.parent())
                        .map(crate::paths::display)
                        .collect();
                    folders.dedup();
                    this.show_error(format!(
                        "Heatblast stopped while saving, so it kept the old contents of {} in {}: \
                         {}. Compare them with the files, then delete the copies.",
                        plural(left.len(), "file"),
                        folders.join(" and "),
                        names.join(", ")
                    ));
                    cx.notify();
                });
            })
            .detach();
        }
        workspace.load_saved_terminals(window, cx);
        workspace.refresh_all(cx);
        workspace
    }

    // ---------- Projects ----------

    /// Saves the config in the background: saving waits for another copy
    /// of Heatblast that's saving too, and a slow disk mustn't stall the
    /// window. Saves take turns; a change made during one is saved after.
    fn save_config(&mut self, cx: &mut Context<Self>) {
        if self.config_broken || !self.config_save.start() {
            return;
        }
        cx.spawn(async move |this, cx| {
            // Read once whatever asked for this is done, so several changes
            // made together are one save.
            let Ok((sent, base, path, slot, turn)) = this.update(cx, |this, _| {
                this.config_save = Turn::Running;
                let slot = this.config_written.clone();
                // No other save is going on, so this doesn't wait.
                let turn = slot.lock().unwrap_or_else(PoisonError::into_inner).turn;
                (
                    this.config.clone(),
                    this.config_base.clone(),
                    this.config_path.clone(),
                    slot,
                    turn,
                )
            }) else {
                return;
            };
            let ours = sent.clone();
            let result = cx
                .background_spawn(
                    async move { save_in_background(&slot, turn, ours, &base, &path) },
                )
                .await;
            let _ = this.update(cx, |this, cx| {
                let mut again = this.config_save.finish();
                if let Ok(mut written) = this.config_written.try_lock() {
                    written.done = None;
                }
                let saved = result.is_ok();
                match result {
                    Ok(None) => {}
                    Ok(Some((merged, notes))) => {
                        again |= this.adopt_config(&sent, merged, cx);
                        if !notes.is_empty() {
                            let detail = notes.join("\n");
                            this.show_error(format!("Couldn't update shared-file rules. {detail}"));
                        }
                    }
                    Err(error) => this.show_error(format!("Couldn't save settings: {error:#}")),
                }
                if again {
                    this.save_config(cx);
                } else {
                    for waiter in this.config_waiters.drain(..) {
                        let _ = waiter.send(saved);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Saves what a quit would lose, before it returns: nothing in the
    /// background is waited for once the app goes.
    fn save_before_quit(&mut self, cx: &mut Context<Self>) {
        self.save_terminals(true, cx);
        if let Err(error) = self.save_config_now() {
            log::warn!("settings changed just before quitting weren't saved: {error:#}");
        }
    }

    /// Finishes a save still going on in the background, on this thread.
    /// Another copy of Heatblast that's stuck, or a slow repository, can't
    /// hold up a quit, or a logout, for long.
    fn save_config_now(&mut self) -> anyhow::Result<()> {
        if self.config_save.is_idle() || self.config_broken {
            return Ok(());
        }
        // One deadline, however many times quitting saves.
        let until = *self
            .quit_by
            .get_or_insert_with(|| Instant::now() + QUIT_WAIT);
        let left = || until.saturating_duration_since(Instant::now());
        let slot = self.config_written.clone();
        let mut written = loop {
            match slot.try_lock() {
                Ok(written) => break written,
                Err(TryLockError::Poisoned(error)) => break error.into_inner(),
                Err(TryLockError::WouldBlock) if !left().is_zero() => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => anyhow::bail!("the last save is stuck"),
            }
        };
        // It wrote what it was sent, which may have changed here since.
        if let Some((sent, merged)) = written.done.take() {
            self.config = crate::config::merge(&sent, &self.config, &merged);
            self.config_base = merged;
        }
        let mut projects = std::mem::take(&mut written.rules);
        if self.config != self.config_base {
            let merged =
                self.config
                    .save_merged(&self.config_base, &self.config_path, Some(left()))?;
            projects.extend(shared_files_changed(&self.config, &self.config_base));
            self.config_base = merged;
        }
        // One that's yet to start has older settings than these.
        written.turn += 1;
        drop(written);
        if projects.is_empty() {
            return Ok(());
        }
        // Git and another copy's lock can both take a while, so it's left
        // behind if it does. Sharing files into a worktree updates the
        // rules again.
        let path = self.config_path.clone();
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || done.send(update_rules(&projects, &path)));
        match finished.recv_timeout(left()) {
            Ok(notes) if notes.is_empty() => Ok(()),
            Ok(notes) => anyhow::bail!("shared-file rules: {}", notes.join("; ")),
            Err(_) => anyhow::bail!("updating shared-file rules took too long"),
        }
    }

    /// Sharing uses saved settings, including any changes the user just made.
    fn config_ready(&mut self) -> impl Future<Output = bool> + use<> {
        let pending = (!self.config_save.is_idle()).then(|| {
            let (sender, receiver) = oneshot::channel();
            self.config_waiters.push(sender);
            receiver
        });
        let usable = !self.config_broken;
        async move {
            match pending {
                Some(receiver) => receiver.await.unwrap_or(false),
                None => usable,
            }
        }
    }

    /// Takes in a config just saved, with what another copy of Heatblast
    /// saved merged in, keeping what changed here since `sent` was saved.
    /// Returns whether it needs saving again.
    fn adopt_config(&mut self, sent: &Config, merged: Config, cx: &mut Context<Self>) -> bool {
        let current = std::mem::take(&mut self.config);
        self.config = crate::config::merge(sent, &current, &merged);
        if self.config.layout.starred != current.layout.starred {
            self.starred_switched();
        }
        if self.config.layout.tabs_in_sidebar() != current.layout.tabs_in_sidebar() {
            self.tabs_moved();
        }
        if self.config.font != current.font {
            self.font_changed();
        }
        if (self.config.theme, self.config.font) != (current.theme, current.font) {
            self.apply_appearance(cx);
        }
        self.config_base = merged;
        self.reconcile_projects(&current, cx)
    }

    /// Makes the projects shown match the config after another copy of
    /// Heatblast added or removed some. One removed there that has tabs
    /// here stays, as removing it here would ask first, and goes back in
    /// the config from `ours`. Returns whether the config changed.
    fn reconcile_projects(&mut self, ours: &Config, cx: &mut Context<Self>) -> bool {
        // A folder that's a repository now, and was added there as one, has
        // its tabs kept: only what it's listed as changes.
        let config = &self.config;
        self.projects
            .retain(|p| !p.is_folder() || config.project(&p.root).is_none());
        // Those first, so one that's a repository now is added below.
        let removed: Vec<PathBuf> = self
            .projects
            .iter()
            .filter(|p| match p.kind {
                ProjectKind::Folder { .. } => self.config.folder(&p.root).is_none(),
                ProjectKind::Repo(_) => self.config.project(&p.root).is_none(),
            })
            .map(|p| p.root.clone())
            .collect();
        let mut changed = false;
        for root in &removed {
            let in_use = self
                .sessions
                .iter()
                .any(|(path, s)| !s.items.is_empty() && self.project_of(path) == Some(root));
            match (ours.project(root), ours.folder(root)) {
                (Some(project), _) if in_use => {
                    self.config.projects.push(project.clone());
                    changed = true;
                }
                (None, Some(folder)) if in_use => {
                    self.config.folders.push(folder.clone());
                    changed = true;
                }
                _ => {
                    // Added again there as a plain folder, it stays one.
                    let folder = self.config.folder(root).cloned();
                    self.drop_project(root, cx);
                    self.config.folders.extend(folder);
                }
            }
        }
        let new = |path: &Path| self.project(path).is_none();
        let projects = self.config.projects.iter().filter(|p| new(&p.path));
        let folders = self.config.folders.iter().filter(|f| new(&f.path));
        let added: Vec<Project> = projects
            .map(|p| Project::new(p.path.clone(), !p.collapsed, p.owner.clone()))
            .chain(folders.map(Project::folder))
            .collect();
        let added: Vec<PathBuf> = added
            .into_iter()
            .map(|project| {
                let root = project.root.clone();
                if project.is_folder() {
                    self.make_way_for_folder(&root, cx);
                }
                self.projects.push(project);
                self.refresh_project(&root, cx);
                root
            })
            .collect();
        // One moved to another owner there is moved here.
        for folder in &self.config.folders {
            let listed = self.projects.iter_mut().find(|p| p.root == folder.path);
            if let Some(ProjectKind::Folder { owner }) = listed.map(|p| &mut p.kind) {
                owner.clone_from(&folder.owner);
            }
        }
        if !added.is_empty() || !removed.is_empty() {
            self.watch_worktrees();
        }
        changed
    }

    /// Opens or folds a project in the sidebar, and remembers it for next
    /// time.
    fn set_expanded(&mut self, root: &Path, expanded: bool, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.iter_mut().find(|p| p.root == root) {
            project.expanded = expanded;
        }
        if let Some(config) = self.config.project_mut(root)
            && config.collapsed == expanded
        {
            config.collapsed = !expanded;
            self.save_config(cx);
        }
        cx.notify();
    }

    /// Forgets a project and everything open in it.
    fn drop_project(&mut self, root: &Path, cx: &mut Context<Self>) {
        let worktrees: Vec<PathBuf> = self
            .project(root)
            .map(|p| p.worktrees.iter().map(|w| w.entry.path.clone()).collect())
            .unwrap_or_default();
        self.forget_saved_project(root, &worktrees, cx);
        // Its settings first, so its stars aren't taken off one by one.
        self.config.projects.retain(|p| p.path != root);
        self.config.folders.retain(|f| f.path != root);
        // Everything open in it goes: its worktrees, its root (a bare
        // repository's, which Git doesn't list), and worktrees just made
        // that Git doesn't list yet. Left behind, their terminals would run
        // on where nothing can reach them.
        let made = self
            .project(root)
            .and_then(Project::repo)
            .map(|repo| repo.made.clone())
            .unwrap_or_default();
        for path in worktrees.iter().chain(&made).chain([&root.to_path_buf()]) {
            self.forget_worktree_state(path, cx);
        }
        self.queue.cancel(&Job::Project(root.to_path_buf()));
        self.projects.retain(|p| p.root != root);
    }

    fn add_project(&mut self, _: &AddProject, window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            // Folders that aren't repositories, to ask about once the ones
            // that are have been added.
            let mut folders = Vec::new();
            for path in paths {
                let task_path = path.clone();
                let root = cx
                    .background_spawn(async move { git::project_at(&task_path) })
                    .await;
                match root {
                    Ok(None) => folders.push(path),
                    Ok(Some(root)) => {
                        let _ = this.update(cx, |this, cx| this.insert_project(root, cx));
                    }
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| {
                            this.show_error(format!("{error:#}"));
                            cx.notify();
                        });
                    }
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                this.ask_about_folders(folders, window, cx)
            });
        })
        .detach();
    }

    /// Whether `path` can be added, and an error if not. The config is JSON,
    /// which can't hold one that isn't UTF-8: saving it would fail, and
    /// every other setting with it.
    fn can_be_saved(&mut self, path: &Path, cx: &mut Context<Self>) -> bool {
        let can = path.to_str().is_some();
        if !can {
            let path = crate::paths::display(path);
            self.show_error(format!("Can't add {path}: its path isn't valid UTF-8."));
            cx.notify();
        }
        can
    }

    fn insert_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if !self.can_be_saved(&root, cx) {
            return;
        }
        self.show_starred(false, cx);
        // A folder that has been made a repository since it was added. Its
        // tabs and star stay.
        let folder = self.config.folder(&root).cloned();
        if folder.is_some() {
            self.config.folders.retain(|f| f.path != root);
            self.projects.retain(|p| p.root != root);
        }
        if self.project(&root).is_some() {
            self.set_expanded(&root, true, cx);
        } else {
            // Another copy of Heatblast may have added it already.
            if self.config.project(&root).is_none() {
                let mut project = ProjectConfig::new(root.clone());
                if folder.is_some_and(|folder| folder.starred) {
                    project.starred.insert(root.clone());
                }
                self.config.projects.push(project);
            }
            self.projects.push(Project::new(root.clone(), true, None));
            self.save_config(cx);
        }
        self.refresh_project(&root, cx);
        cx.notify();
    }

    fn remove_project(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let stops = self.what_would_stop(|path| self.project_of(path) == Some(root), cx);
        let stays = if self.is_folder(root) {
            "This only removes the folder from Heatblast. Its files aren't deleted, and the \
             projects in it stay in the list."
        } else {
            "This only removes it from Heatblast. Your project files aren't deleted."
        };
        let detail = format!("{stays}{stops}");
        let name = self
            .project(root)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Remove {name} from Heatblast?"),
            Some(&detail),
            &["Remove", "Cancel"],
            cx,
        );
        let root = root.to_path_buf();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                this.drop_project(&root, cx);
                // Its folders aren't watched any more.
                this.watch_worktrees();
                this.modal = None;
                this.save_config(cx);
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- Sidebars ----------

    fn toggle_sidebar(&mut self, edge: Edge, window: &mut Window, cx: &mut Context<Self>) {
        // Hiding the panel with the keyboard moves it to the shown tab now,
        // rather than once the next frame finds it gone (`on_focus_lost`).
        if edge == Edge::Right && self.panel_has_focus(window, cx) {
            window.focus(&self.fallback_focus(cx), cx);
        }
        let layout = &mut self.config.layout;
        let shown = match edge {
            Edge::Left => {
                layout.left.open = !layout.left.open;
                if layout.side_tabs {
                    self.tabs_moved();
                }
                false
            }
            Edge::Right => {
                layout.right.open = !layout.right.open;
                layout.right.open
            }
        };
        self.save_config(cx);
        // Only the right sidebar coming back has something to load.
        if shown {
            self.right_panel_shown(window, cx);
        }
        cx.notify();
    }

    /// What the right sidebar shows when it's open: the panel picked, or in
    /// a folder, which has no Git to show, its files. The pick is kept, and
    /// is back with the next worktree.
    fn panel(&self) -> Panel {
        match self.selected_folder() {
            Some(_) => Panel::Files,
            None => self.config.layout.panel,
        }
    }

    /// Shows `panel` in the right sidebar, opening it if it's closed.
    /// A folder only has the Files panel, so there it's shown without
    /// changing which one worktrees show.
    fn show_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        let in_folder = self.selected_folder().is_some();
        if in_folder && panel != Panel::Files {
            return;
        }
        if self.config.layout.right.open && self.panel() == panel {
            return;
        }
        if self.panel_has_focus(window, cx) {
            window.focus(&self.fallback_focus(cx), cx);
        }
        let layout = &mut self.config.layout;
        layout.right.open = true;
        if !in_folder {
            layout.panel = panel;
        }
        self.save_config(cx);
        self.right_panel_shown(window, cx);
        cx.notify();
    }

    /// The right sidebar may now show something it didn't: load it.
    fn right_panel_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        self.ensure_tree(&path, window, cx);
        self.ensure_find(&path, window, cx);
        // Always read it again: while it was hidden, nothing kept it current.
        if self.changes_panel_open() {
            self.load_diff(&path, cx);
        }
        self.follow_history(&path, cx);
    }

    /// Reads the worktree's history if the History panel shows it and it's
    /// out of date: never read, or its HEAD or its base moved.
    fn follow_history(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.config.layout.right.open
            || self.panel() != Panel::History
            || self.selected.as_deref() != Some(path)
        {
            return;
        }
        let worktree = self.worktree(path);
        let head = worktree.and_then(|w| w.entry.head.clone());
        let base = worktree.and_then(|w| {
            Some(history::Base {
                name: git::short_ref(w.base.base.as_deref()?).to_string().into(),
                commit: w.base.commit.clone()?,
            })
        });
        let Some(history) = self.sessions.get_mut(path).map(|s| &mut s.history) else {
            return;
        };
        if history.stale(head.as_deref(), base.as_ref()) {
            let read = history.reread(head.as_deref(), base);
            self.read_history(path, read, cx);
        }
    }

    fn invalidate_history(&mut self, project: Option<&Path>, cx: &mut Context<Self>) {
        let paths: Vec<_> = self
            .sessions
            .keys()
            .filter(|path| project.is_none() || self.project_of(path) == project)
            .cloned()
            .collect();
        for path in paths {
            if let Some(session) = self.sessions.get_mut(&path) {
                session.history.invalidate();
            }
            self.follow_history(&path, cx);
        }
    }

    /// The next page of older commits: what Load More asks for.
    fn more_history(&mut self, path: &Path, cx: &mut Context<Self>) {
        let read = self
            .sessions
            .get_mut(path)
            .and_then(|s| s.history.next_page());
        self.read_history(path, read, cx);
    }

    fn read_history(&mut self, path: &Path, read: Option<history::Read>, cx: &mut Context<Self>) {
        cx.notify();
        let Some(read) = read else {
            return;
        };
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let (worktree, task_read) = (path.clone(), read.clone());
            let result = cx
                .background_spawn(async move { history::run(&worktree, &task_read) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(session) = this.sessions.get_mut(&path)
                    && session.history.finish(&read, result)
                {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn changes_panel_open(&self) -> bool {
        self.config.layout.right.open && self.panel() == Panel::Changes
    }

    /// Lets go of the diffs of worktrees not shown, so each worktree
    /// looked at doesn't keep its diffs for good. Only on leaving a
    /// worktree: switching panels within one would just read it again.
    fn unload_hidden_diffs(&mut self) {
        let selected = self.selected.clone();
        for (path, session) in &mut self.sessions {
            if Some(path) != selected.as_ref() {
                session.diff.unload();
                session.local.unload();
            }
        }
    }

    /// Whether the worktree's diff is on screen, in the Changes panel or
    /// tab, and so kept current as files change.
    fn diff_on_screen(&self, path: &Path) -> bool {
        self.selected.as_deref() == Some(path)
            && (self.changes_panel_open()
                || self
                    .sessions
                    .get(path)
                    .is_some_and(Session::showing_changes))
    }

    fn resize_sidebar(
        &mut self,
        event: &DragMoveEvent<DraggedEdge>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport = window.viewport_size().width / px(1.);
        let x = event.event.position.x / px(1.);
        let centre = self.centre_min_width();
        let layout = &mut self.config.layout;
        // Dragged from the widths they're drawn at, in a window too narrow
        // for the ones they were given.
        (layout.left.width, layout.right.width) =
            shown_widths(layout.left, layout.right, viewport, centre);
        let (sidebar, other, wanted) = match event.drag(cx).0 {
            Edge::Left => (&mut layout.left, layout.right, x),
            Edge::Right => (&mut layout.right, layout.left, viewport - x),
        };
        let width = sidebar_width(wanted, viewport, other.open.then_some(other.width), centre);
        if sidebar.width != width {
            sidebar.width = width;
            cx.notify();
        }
    }

    /// The selected worktree's file tree, made the first time it's needed.
    /// Makes the worktree's Search panel if it's shown and not made yet.
    fn ensure_find(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<Entity<FindPanel>> {
        if !self.config.layout.right.open || self.panel() != Panel::Search {
            return None;
        }
        let session = self.sessions.get_mut(path)?;
        if let Some((panel, _)) = &session.find {
            return Some(panel.clone());
        }
        let panel = cx.new(|cx| FindPanel::new(path.to_path_buf(), window, cx));
        let worktree = path.to_path_buf();
        let events = cx.subscribe_in(&panel, window, move |this, _, event, window, cx| {
            let FindEvent::Open { path, line, at } = event;
            this.open_match(&worktree, path, *line, at.clone(), window, cx);
        });
        session.find = Some((panel.clone(), events));
        Some(panel)
    }

    /// Find in Files: shows the Search panel with its field ready to type in.
    fn find_in_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.needs_repository("search its files", cx) {
            return;
        }
        let Some(path) = self.selected.clone() else {
            return;
        };
        self.show_panel(Panel::Search, window, cx);
        if let Some(panel) = self.ensure_find(&path, window, cx) {
            panel.update(cx, |panel, cx| panel.focus(window, cx));
        }
        cx.notify();
    }

    /// Opens a file Find in Files found, with the match selected.
    fn open_match(
        &mut self,
        worktree: &Path,
        file: &Path,
        line: usize,
        at: std::ops::Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_file(worktree, file, window, cx);
        let path = worktree.join(file);
        let editor = self.sessions.get(worktree).and_then(|session| {
            session.items.iter().find_map(|item| match item {
                Item::Editor(editor) if editor.read(cx).path() == path => Some(editor.clone()),
                _ => None,
            })
        });
        if let Some(editor) = editor {
            editor.update(cx, |editor, cx| editor.go_to(line, at, window, cx));
        }
    }

    fn ensure_tree(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        if !self.config.layout.right.open || self.panel() != Panel::Files {
            return;
        }
        let statuses = self
            .worktree(path)
            .and_then(|w| w.files.clone())
            .unwrap_or_default();
        let Some(session) = self.sessions.get_mut(path) else {
            return;
        };
        if let Some((tree, _)) = &session.tree {
            if std::mem::take(&mut session.tree_stale) {
                tree.update(cx, |tree, cx| tree.reload_all(cx));
            }
            return;
        }
        let root = path.to_path_buf();
        let tree = cx.new(|cx| {
            let mut tree = FileTree::new(root, cx);
            tree.set_statuses(statuses, cx);
            tree
        });
        let worktree = path.to_path_buf();
        let subscription =
            cx.subscribe_in(
                &tree,
                window,
                move |this, _, event, window, cx| match event {
                    TreeEvent::Open { path, focus } => {
                        this.open_file(&worktree, path, window, cx);
                        // Showing the tab gave it the keyboard; a single
                        // click leaves it with the tree. No frame is drawn
                        // in between, so the tree never hears it left.
                        if !focus && let Some(tree) = this.tree_of(&worktree) {
                            let tree = tree.read(cx).focus_handle(cx);
                            window.focus(&tree, cx);
                        }
                    }
                    TreeEvent::Failed(error) => this.show_error(error.clone()),
                    TreeEvent::Create { kind, path } => this.apply_name(
                        worktree.clone(),
                        NameAction::New(*kind),
                        path.clone(),
                        window,
                        cx,
                    ),
                    TreeEvent::Rename { from, to } => this.apply_name(
                        worktree.clone(),
                        NameAction::Rename(from.clone()),
                        to.clone(),
                        window,
                        cx,
                    ),
                    TreeEvent::Delete(paths) => {
                        this.trash_files(&worktree, paths.clone(), window, cx)
                    }
                    TreeEvent::Move { paths, folder } => {
                        this.move_files(worktree.clone(), paths.clone(), folder.clone(), cx)
                    }
                },
            );
        session.tree = Some((tree, subscription));
    }

    /// Shows the Changes tab, opening it if need be, scrolled to `file`.
    /// Opens the review since the base, scrolled to `file` if given.
    fn open_changes(
        &mut self,
        worktree: &Path,
        file: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let file = file.map(|file| (file, false));
        self.open_review(worktree, Review::Since, file, window, cx);
    }

    /// Scrolls a review, and the panel, to the file it was asked to show.
    fn reveal_in_diff(&mut self, worktree: &Path, review: Review) {
        let Some(diff) = self
            .sessions
            .get_mut(worktree)
            .map(|s| s.review_mut(review))
        else {
            return;
        };
        if diff.load == Load::Never {
            return;
        }
        let Some((file, staged)) = diff.reveal.take() else {
            return;
        };
        let part = match (review, staged) {
            (Review::Local, true) => 0..diff.staged,
            (Review::Local, false) => diff.staged..diff.files.len(),
            (Review::Since, _) => 0..diff.files.len(),
        };
        let found = diff.files[part.clone()]
            .iter()
            .position(|f| f.path == file)
            .map(|ix| ix + part.start)
            // A file staged meanwhile, or the other way round.
            .or_else(|| diff.files.iter().position(|f| f.path == file));
        let Some(ix) = found else {
            return;
        };
        diff.picked_file = Some((file, ix < diff.staged));
        if let Some(&row) = diff.file_rows.get(ix) {
            diff.scroll.scroll_to(gpui::ListOffset {
                item_ix: row,
                offset_in_item: px(0.),
            });
        }
        self.reveal_in_panel(worktree, review, ix);
    }

    // ---------- Refreshing ----------

    /// Re-reads every project's worktrees and every worktree's changes.
    fn refresh_all(&mut self, cx: &mut Context<Self>) {
        for project in &self.projects {
            self.queue.request(Job::Project(project.root.clone()));
            if project.is_folder() {
                continue;
            }
            for worktree in project.worktrees.iter().filter(|w| w.is_live()) {
                let path = worktree.entry.path.clone();
                self.triggers.insert(path.clone(), None);
                self.queue.request(Job::Worktree(path));
            }
        }
        // Open files too, in case the watcher missed a change.
        let editors: Vec<_> = self
            .sessions
            .values()
            .flat_map(Session::editors)
            .cloned()
            .collect();
        for editor in editors {
            editor.update(cx, |editor, cx| editor.check_disk(cx));
        }
        self.run_jobs(cx);
    }

    fn refresh_project(&mut self, root: &Path, cx: &mut Context<Self>) {
        self.queue.request(Job::Project(root.to_path_buf()));
        self.run_jobs(cx);
    }

    /// Asks for a worktree's changes to be re-read. With `changed`, only if
    /// one of those files isn't ignored by Git.
    fn refresh_worktree(&mut self, path: PathBuf, changed: Option<Vec<PathBuf>>) {
        if self.deleting.contains(&path) || self.is_folder(&path) {
            return;
        }
        match (self.triggers.get_mut(&path), changed) {
            (Some(Some(waiting)), Some(changed)) => waiting.extend(changed),
            (Some(slot), None) => *slot = None,
            (Some(None), Some(_)) => {}
            (None, changed) => {
                self.triggers.insert(path.clone(), changed);
            }
        }
        self.queue.request(Job::Worktree(path));
    }

    /// Starts as many waiting jobs as the queue allows.
    fn run_jobs(&mut self, cx: &mut Context<Self>) {
        while let Some(job) = self.queue.next() {
            match &job {
                Job::Project(root) => self.start_project_job(root.clone(), job.clone(), cx),
                Job::Worktree(path) => self.start_worktree_job(path.clone(), job.clone(), cx),
            }
        }
    }

    fn start_project_job(&mut self, root: PathBuf, job: Job, cx: &mut Context<Self>) {
        let Some(project) = self.project(&root) else {
            self.queue.finished(&job);
            return;
        };
        let known = project
            .repo()
            .map(|repo| (repo.reflogs.clone(), repo.origin.clone()));
        let base_override = self
            .config
            .project(&root)
            .and_then(|p| p.base_branch.clone());
        cx.spawn(async move |this, cx| {
            let task_root = root.clone();
            let result = cx
                .background_spawn(async move {
                    let Some((reflogs, origin)) = known else {
                        return folders::load(&task_root);
                    };
                    let mut reflogs = reflogs.lock().unwrap_or_else(|e| e.into_inner());
                    let read = load_project(&task_root, base_override, origin, &mut reflogs);
                    ProjectState::Repo(read)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.queue.finished(&job);
                this.apply_project(&root, result, cx);
                this.run_jobs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn start_worktree_job(&mut self, path: PathBuf, job: Job, cx: &mut Context<Self>) {
        let trigger = self.triggers.remove(&path).flatten();
        let base = self.base_of(&path);
        let epoch = self.ignored_epoch;
        let use_diff = self.diff_on_screen(&path);
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let mut result = cx
                .background_spawn(async move { load_worktree(&task_path, base, trigger, use_diff) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.queue.finished(&job);
                if this.ignored_epoch != epoch {
                    result.ignored_dirs.clear();
                }
                // Read before its deletion started, or as it went.
                if !this.deleting.contains(&path) {
                    this.apply_worktree(&path, result, cx);
                }
                this.run_jobs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_project(&mut self, root: &Path, state: ProjectState, cx: &mut Context<Self>) {
        let Some(project) = self.projects.iter_mut().find(|p| p.root == root) else {
            return;
        };
        let read = match (&mut project.kind, state) {
            (ProjectKind::Folder { .. }, ProjectState::Folder(read)) => {
                read.map(|()| (vec![folders::entry(root)], HashMap::new()))
            }
            (ProjectKind::Repo(repo), ProjectState::Repo(read)) => read.map(|state| {
                repo.base = state.base;
                repo.git_dir = state.git_dir;
                repo.origin = state.origin;
                (state.worktrees, state.bases)
            }),
            // It was the other kind when this read began. Another was asked
            // for when that changed.
            (ProjectKind::Folder { .. }, ProjectState::Repo(_))
            | (ProjectKind::Repo(_), ProjectState::Folder(_)) => return,
        };
        project.loaded = true;
        let (entries, mut bases) = match read {
            Ok(read) => read,
            Err(error) => {
                project.error = Some(format!("{error:#}").into());
                return;
            }
        };
        project.error = None;
        let first_list = project.worktrees.is_empty();
        let mut old: HashMap<PathBuf, Worktree> = project
            .worktrees
            .drain(..)
            .map(|w| (w.entry.path.clone(), w))
            .collect();
        let mut stale = Vec::new();
        for entry in entries {
            let previous = old.remove(&entry.path);
            let base = bases.remove(&entry.path).unwrap_or_default();
            // Only worktrees whose commit, branch or base moved need Git
            // again: what they're compared against is all that changes.
            let unchanged = previous.as_ref().is_some_and(|w| {
                w.files.is_some()
                    && w.entry.head == entry.head
                    && w.entry.branch == entry.branch
                    && w.base == base
            });
            if !unchanged && !entry.prunable {
                stale.push(entry.path.clone());
            }
            project.worktrees.push(Worktree {
                files: previous.and_then(|w| w.files),
                base,
                entry,
                gone: false,
            });
        }
        let owner = project.owner().map(str::to_string);
        let listed: HashSet<PathBuf> = project
            .worktrees
            .iter()
            .map(|w| w.entry.path.clone())
            .collect();
        if let Some(repo) = project.repo_mut() {
            repo.made.retain(|path| !listed.contains(path));
        }
        let mut forget = Vec::new();
        for (gone, previous) in old {
            self.queue.cancel(&Job::Worktree(gone.clone()));
            self.triggers.remove(&gone);
            self.ignored_dirs.remove(&gone);
            // Its terminals and edits stay reachable, from a row marked gone.
            if self
                .sessions
                .get(&gone)
                .is_some_and(|s| !s.items.is_empty())
            {
                project.worktrees.push(Worktree {
                    files: None,
                    gone: true,
                    ..previous
                });
            } else {
                forget.push(gone);
            }
        }
        for gone in forget {
            self.forget_worktree_state(&gone, cx);
        }
        self.settle_rows(root, cx);
        if first_list {
            self.forget_old_stars(root, &listed, cx);
        }
        for path in stale {
            self.refresh_worktree(path, None);
        }
        if let Some(config) = self.config.project_mut(root)
            && config.owner != owner
        {
            config.owner.clone_from(&owner);
            self.save_config(cx);
        }
        if let Some(owner) = owner {
            self.want_avatar(&owner, cx);
        }
        self.prune_saved_terminals(root, cx);
        // A commit, checkout or rebase moved HEAD: the history follows.
        if let Some(path) = self.selected.clone() {
            self.follow_history(&path, cx);
        }
        self.watch_worktrees();
        cx.notify();
    }

    /// Forgets what's known to be ignored in `worktree`, or everywhere, as
    /// when ignore rules change.
    fn forget_ignored(&mut self, worktree: Option<&Path>) {
        self.ignored_epoch += 1;
        match worktree {
            Some(worktree) => {
                self.ignored_dirs.remove(worktree);
            }
            None => self.ignored_dirs.clear(),
        }
    }

    fn apply_worktree(&mut self, path: &Path, result: WorktreeState, cx: &mut Context<Self>) {
        if !self.worktree(path).is_some_and(Worktree::is_live) {
            return;
        }
        self.ignored_dirs
            .entry(path.to_path_buf())
            .or_default()
            .extend(result.ignored_dirs);
        if result.use_diff {
            if self.diff_on_screen(path) {
                #[cfg(test)]
                {
                    self.worktree_loads += 1;
                }
                self.load_diff(path, cx);
            } else {
                self.refresh_worktree(path.to_path_buf(), None);
            }
            return;
        }
        let Some(files) = result.files else {
            return;
        };
        #[cfg(test)]
        {
            self.worktree_loads += 1;
        }
        self.set_files(path, files.ok().map(Arc::new), cx);
        // Keep an open diff current while agents work. Git re-read this
        // worktree because something that matters moved: a file that isn't
        // ignored, its commit, or the base it's compared with.
        if self.diff_on_screen(path) {
            self.load_diff(path, cx);
        }
    }

    /// Records which files of `worktree` changed: its count in the sidebar
    /// and its file tree's colours. From its status, or from the diff when
    /// that's on screen, which is the same Git answer and often newer.
    fn set_files(
        &mut self,
        path: &Path,
        files: Option<Arc<BTreeMap<PathBuf, FileStatus>>>,
        cx: &mut Context<Self>,
    ) {
        let Some(worktree) = self
            .projects
            .iter_mut()
            .flat_map(|p| &mut p.worktrees)
            .find(|w| w.entry.path == path)
        else {
            return;
        };
        if worktree.files.as_deref() == files.as_deref() && files.is_some() {
            return;
        }
        worktree.files = files.clone();
        let statuses = files.unwrap_or_default();
        if let Some((tree, _)) = self.sessions.get(path).and_then(|s| s.tree.as_ref()) {
            tree.update(cx, |tree, cx| tree.set_statuses(statuses, cx));
        }
    }

    /// Watches every worktree folder, and each `.git` folder that isn't
    /// inside one.
    fn watch_worktrees(&mut self) {
        let mut places = Places::default();
        let mut folders = BTreeSet::new();
        let home = dirs::home_dir();
        for project in &self.projects {
            // Something in the home folder changes all the time, so a folder
            // that has it all isn't watched: Refresh reads its files again.
            if project.is_folder() && home.as_ref().is_some_and(|h| h.starts_with(&project.root)) {
                continue;
            }
            for worktree in &project.worktrees {
                if worktree.is_live() {
                    places.add_worktree(&worktree.entry.path, &project.root);
                    folders.insert(worktree.entry.path.clone());
                }
            }
            if let Some(git_dir) = project.repo().and_then(|repo| repo.git_dir.as_ref()) {
                places.add_git_dir(git_dir, &project.root);
                if !folders.iter().any(|folder| git_dir.starts_with(folder)) {
                    folders.insert(git_dir.clone());
                }
            }
        }
        self.places = places;
        if let Err(error) = self.watcher.watch_only(folders) {
            self.watch_failed(&error);
        }
    }

    /// Without a watcher, or with one that can't watch everything, changes
    /// still show up, through the slow poll.
    fn watch_failed(&mut self, error: &notify::Error) {
        if !self.watch_failed {
            self.watch_failed = true;
            let text = format!(
                "Heatblast can't watch these folders for changes ({error}), so it will \
                 check every {} seconds instead.",
                POLL_EVERY.as_secs()
            );
            // Added to what's already said, as that may matter more: saved
            // terminals that couldn't be loaded, say.
            match &mut self.notice {
                Some(notice) => {
                    log::warn!("{text}");
                    notice.text = format!("{} {text}", notice.text).into();
                }
                None => self.show_error(text),
            }
        }
    }

    /// Reads the file trees of `worktrees` again: now for the one on screen,
    /// when next shown for the others, so a refresh doesn't re-read trees
    /// nobody is looking at.
    fn reload_trees(
        &mut self,
        worktrees: impl IntoIterator<Item = PathBuf>,
        cx: &mut Context<Self>,
    ) {
        for worktree in worktrees {
            self.invalidate_file_list(&worktree, cx);
            let on_screen = self.selected.as_ref() == Some(&worktree);
            let Some(session) = self.sessions.get_mut(&worktree) else {
                continue;
            };
            let Some((tree, _)) = &session.tree else {
                continue;
            };
            if on_screen {
                tree.update(cx, |tree, cx| tree.reload_all(cx));
            } else {
                session.tree_stale = true;
            }
        }
    }

    /// Every file tree, for when changes may have been missed.
    fn reload_all_trees(&mut self, cx: &mut Context<Self>) {
        let all: Vec<PathBuf> = self.sessions.keys().cloned().collect();
        self.reload_trees(all, cx);
    }

    /// Turns a batch of file events into refreshes.
    fn files_changed(&mut self, batch: Vec<WatchEvent>, cx: &mut Context<Self>) {
        let mut changed: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let mut git_changed = HashSet::new();
        let mut excludes = HashSet::new();
        let mut indexes = HashSet::new();
        let mut membership_changed = HashSet::new();
        let mut shallow = HashSet::new();
        for event in batch {
            let (paths, membership) = match event {
                WatchEvent::Paths { paths, membership } => (paths, membership),
                WatchEvent::Limited(error) => {
                    self.watch_failed(&error);
                    continue;
                }
                WatchEvent::Rescan => {
                    self.forget_ignored(None);
                    self.reload_all_trees(cx);
                    self.invalidate_history(None, cx);
                    self.refresh_all(cx);
                    return;
                }
            };
            for path in paths {
                match self.places.classify(&path) {
                    Some(Change::File { worktree, relative }) => {
                        let ignore_rule = relative
                            .file_name()
                            .is_some_and(|name| name == ".gitignore");
                        let known_ignored = self
                            .ignored_dirs
                            .get(&worktree)
                            .is_some_and(|ignored| watch::is_ignored(ignored, &relative));
                        if ignore_rule || (membership && !known_ignored) {
                            membership_changed.insert(worktree.clone());
                        }
                        changed.entry(worktree).or_default().push(relative)
                    }
                    Some(Change::Git { project }) => {
                        git_changed.insert(project);
                    }
                    Some(Change::Index { worktree }) => {
                        indexes.insert(worktree);
                    }
                    Some(Change::Shallow { project }) => {
                        shallow.insert(project);
                    }
                    Some(Change::Exclude { project }) => {
                        excludes.insert(project);
                    }
                    None => {}
                }
            }
        }
        for project in excludes {
            // The ignore rules every worktree shares: what each ignores, and
            // so which of its files count as changes, may be different now.
            let worktrees: Vec<PathBuf> = self
                .projects
                .iter()
                .filter(|p| p.root == project)
                .flat_map(|p| p.worktrees.iter().map(|w| w.entry.path.clone()))
                .collect();
            for worktree in &worktrees {
                self.forget_ignored(Some(worktree));
                indexes.insert(worktree.clone());
            }
            self.reload_trees(worktrees, cx);
        }
        for project in shallow {
            self.invalidate_history(Some(&project), cx);
        }
        for project in git_changed {
            self.queue.request(Job::Project(project));
        }
        // Something was staged or unstaged: the counts and the review may
        // differ though no file did.
        for worktree in indexes {
            membership_changed.insert(worktree.clone());
            self.refresh_worktree(worktree, None);
        }
        for worktree in membership_changed {
            self.invalidate_file_list(&worktree, cx);
        }
        self.files_changed_under_editors(&changed, cx);
        self.files_changed_in_folders(&changed, cx);
        for (worktree, mut paths) in changed {
            // The tree shows ignored files too, so it hears of every change.
            if let Some(session) = self.sessions.get(&worktree)
                && let Some((tree, _)) = &session.tree
            {
                tree.update(cx, |tree, cx| tree.files_changed(&paths, cx));
            }
            if paths
                .iter()
                .any(|p| p.file_name().is_some_and(|name| name == ".gitignore"))
            {
                self.forget_ignored(Some(&worktree));
                self.refresh_worktree(worktree, None);
                continue;
            }
            if let Some(ignored) = self.ignored_dirs.get(&worktree) {
                paths.retain(|path| !watch::is_ignored(ignored, path));
            }
            paths.sort();
            paths.dedup();
            if !paths.is_empty() {
                self.refresh_worktree(worktree, Some(paths));
            }
        }
        self.run_jobs(cx);
    }

    /// Open files that changed on disk, such as an agent's edits, are read
    /// again. A file can be open in one worktree and changed through
    /// another, when it's a shared file linked between them, so files are
    /// compared by where they really are.
    fn files_changed_under_editors(
        &mut self,
        changed: &HashMap<PathBuf, Vec<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        let editors: Vec<_> = self
            .sessions
            .values()
            .flat_map(Session::editors)
            .cloned()
            .collect();
        if editors.is_empty() {
            return;
        }
        let mut paths = HashSet::new();
        for (worktree, files) in changed {
            let real = worktree.canonicalize().ok();
            for file in files {
                paths.insert(worktree.join(file));
                if let Some(real) = &real {
                    paths.insert(real.join(file));
                }
            }
        }
        for editor in editors {
            let editor_paths = editor.read(cx).paths();
            if editor_paths.iter().any(|p| paths.contains(p)) {
                editor.update(cx, |editor, cx| editor.check_disk(cx));
            }
        }
    }

    // ---------- Worktrees ----------

    fn select(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.restore_terminals(&path, window, cx);
        let session = self
            .sessions
            .entry(path.clone())
            .or_insert_with(Session::new);
        session.seen_at = Instant::now();
        session.bell = false;
        let focus = session.active_item().and_then(|item| item.focus_handle(cx));
        self.selected = Some(path.clone());
        self.unload_hidden_diffs();
        self.ensure_tree(&path, window, cx);
        window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        if self.diff_on_screen(&path) {
            self.load_diff(&path, cx);
        }
        self.follow_history(&path, cx);
        cx.notify();
    }

    fn visible_worktrees(&self) -> Vec<PathBuf> {
        self.projects_by_owner()
            .into_iter()
            .flat_map(|group| group.projects)
            .map(|(_, project)| project)
            .filter(|p| self.is_open(p))
            .flat_map(|p| self.listed_worktrees(p))
            .map(|(_, w)| w.entry.path.clone())
            .collect()
    }

    fn step_worktree(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let all = self.visible_worktrees();
        if all.is_empty() {
            return;
        }
        let current = self
            .selected
            .as_ref()
            .and_then(|s| all.iter().position(|p| p == s));
        let next = match current {
            Some(ix) => (ix as isize + step).rem_euclid(all.len() as isize) as usize,
            None => 0,
        };
        self.select(all[next].clone(), window, cx);
    }

    fn open_new_worktree(&mut self, project: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new("feat/my-change", cx));
        cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Submit => this.create_worktree(window, cx),
            TextInputEvent::Cancel => this.close_modal(window, cx),
            TextInputEvent::Changed => {
                this.new_worktree_changed(cx);
                cx.notify();
            }
        })
        .detach();
        let start = branch_select(window, cx);
        cx.subscribe_in(&start, window, |this, _, _: &SelectEvent<_>, _, cx| {
            if let Some(Modal::NewWorktree { error, .. }) = &mut this.modal {
                *error = None;
            }
            cx.notify();
        })
        .detach();
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);

        // The project's base branch is the usual start, so it's chosen.
        let base = self.project(&project).and_then(Project::base).cloned();
        let root = project.clone();
        let field = start.clone();
        let id = self.open_modal(Modal::NewWorktree {
            project,
            input,
            start,
            refs: None,
            target: None,
            fetch: true,
            open: Arc::new(()),
            error: None,
            busy: false,
        });
        let loaded = move |this: &mut Self, list: &[git::Branch], names, cx: &mut Context<Self>| {
            if let Some(Modal::NewWorktree { refs, .. }) = this.modal_for(id) {
                *refs = Some(Refs {
                    branches: list.to_vec(),
                    remotes: names,
                });
                this.new_worktree_changed(cx);
            }
        };
        // Until then, or without the list, the base branch is still used.
        self.fill_branch_select(field, root, base, loaded, window, cx);
        cx.notify();
    }

    /// Lists the project's branches in a [`branch_select`], with `chosen`
    /// picked, and tells `loaded` the branches and the remotes' names.
    fn fill_branch_select(
        &self,
        field: Entity<BranchSelect>,
        root: PathBuf,
        chosen: Option<String>,
        loaded: impl FnOnce(&mut Self, &[git::Branch], Vec<String>, &mut Context<Self>) + 'static,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let (list, names) = git::branches(&root)?;
                    let chosen = chosen.and_then(|chosen| git::full_ref(&root, &chosen));
                    anyhow::Ok((list, names, chosen))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((list, names, chosen)) => {
                    loaded(this, &list, names, cx);
                    field.update(cx, |field, cx| {
                        field.set_items(SearchableVec::new(list), window, cx);
                        if let Some(chosen) = &chosen {
                            field.set_selected_value(chosen, window, cx);
                        }
                    });
                    cx.notify();
                }
                Err(error) => log::warn!("couldn't list branches: {error:#}"),
            });
        })
        .detach();
    }

    /// The branch name or the branch list changed: what was wrong may not
    /// be, and the folder it would go in may differ.
    fn new_worktree_changed(&mut self, cx: &mut Context<Self>) {
        let home = self.worktrees_home.clone();
        let Some(Modal::NewWorktree {
            project,
            input,
            refs,
            target,
            error,
            ..
        }) = &mut self.modal
        else {
            return;
        };
        *error = None;
        let typed = input.read(cx).text().trim().to_string();
        let Refs { branches, remotes } = refs.as_ref().unwrap_or(&NO_REFS);
        let checkout = git::checkout(branches, remotes, &typed);
        *target = (!typed.is_empty() && checkout.problem(&typed).is_none())
            .then(|| git::default_worktree_path(&home, project, checkout.branch(&typed)));
    }

    fn create_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::NewWorktree {
            project,
            input,
            start,
            fetch,
            open,
            refs,
            busy,
            error,
            ..
        }) = &mut self.modal
        else {
            return;
        };
        // As the checkbox shows it: off, and disabled, only when it's known
        // there's no remote. Before the list loads, fetching finds out.
        let fetch = *fetch && refs.as_ref().is_none_or(|refs| !refs.remotes.is_empty());
        let still_open = Arc::downgrade(open);
        if *busy {
            return;
        }
        let branch = input.read(cx).text().trim().to_string();
        if branch.is_empty() {
            *error = Some("Enter a branch name.".into());
            cx.notify();
            return;
        }
        // Until the list loads, the base branch; with neither, the current
        // commit.
        let start = start.read(cx).selected_value().cloned();
        *busy = true;
        *error = None;
        let root = project.clone();
        let home = self.worktrees_home.clone();
        let start = start.or_else(|| self.project(&root).and_then(Project::base).cloned());
        let config_path = self.config_path.clone();
        let config_ready = self.config_ready();
        let id = self.modal_id;
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let task_root = root.clone();
            let settings_saved = config_ready.await;
            let result = cx
                .background_spawn(async move {
                    let root = task_root;
                    // Fetched before anything is made, so a failure leaves
                    // nothing behind and the dialog open to try again.
                    let cancelled = || still_open.upgrade().is_none();
                    let fresh = if fetch {
                        match git::fresh_start(&root, &branch, start.as_deref()) {
                            Ok(fresh) => Some(fresh),
                            // Closed while fetching: that was a Cancel, and
                            // what went wrong no longer matters to anyone.
                            Err(_) if cancelled() => return Ok(None),
                            Err(error) => return Err(error),
                        }
                    } else {
                        None
                    };
                    if cancelled() {
                        return Ok(None);
                    }
                    let (created, fetched) = match fresh {
                        Some(fresh) => (fresh.create_worktree(&root, &home, &branch)?, fresh.note),
                        None => (
                            git::create_worktree(&root, &home, &branch, start.as_deref())?,
                            None,
                        ),
                    };
                    let path = created.path;
                    // Where it started couldn't be recorded: worth saying
                    // with whatever the fetch had to say.
                    let fetched = match (fetched, created.base_note) {
                        (Some(a), Some(b)) => Some(format!("{a} {b}")),
                        (a, b) => a.or(b),
                    };
                    let note = populate(
                        &root,
                        std::slice::from_ref(&path),
                        &config_path,
                        settings_saved,
                    );
                    anyhow::Ok(Some((path, fetched, note)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(None) => {}
                Ok(Some((path, fetched, note))) => {
                    // Terminals saved for an old worktree at the same path
                    // aren't this one's.
                    this.forget_saved_terminals(&path, cx);
                    this.refresh_project(&root, cx);
                    // Its project was removed while it was made: nothing
                    // opens in it, where nothing could reach it.
                    let project = this.projects.iter_mut().find(|p| p.root == root);
                    let Some(repo) = project.and_then(Project::repo_mut) else {
                        if this.modal_for(id).is_some() {
                            this.modal = None;
                        }
                        cx.notify();
                        return;
                    };
                    repo.made.push(path.clone());
                    // Its row would be out of sight in a folded project.
                    this.set_expanded(&root, true, cx);
                    if this.modal_for(id).is_some() {
                        this.modal = None;
                        // A problem outranks news about where it started.
                        if let Some(note) = note {
                            this.show_error(note);
                        } else if let Some(fetched) = fetched {
                            this.notice = Some(Notice {
                                text: fetched.into(),
                                is_error: false,
                                command: None,
                            });
                        }
                        // Only the starred ones listed wouldn't have it.
                        this.show_starred(false, cx);
                        this.select(path.clone(), window, cx);
                        this.open_terminal(&path, window, cx);
                    } else {
                        // Its dialog was closed while it was made: say so,
                        // without taking the keyboard from what's open now.
                        let mut text =
                            format!("The worktree {} is ready.", crate::paths::display(&path));
                        if let Some(fetched) = fetched {
                            text = format!("{text} {fetched}");
                        }
                        if let Some(note) = note {
                            text = format!("{text} {note}");
                        }
                        this.notice = Some(Notice {
                            text: text.into(),
                            is_error: false,
                            command: None,
                        });
                        cx.notify();
                    }
                }
                Err(error) => {
                    if let Some(Modal::NewWorktree {
                        error: slot, busy, ..
                    }) = this.modal_for(id)
                    {
                        *slot = Some(format!("{error:#}").into());
                        *busy = false;
                    } else {
                        this.show_error(format!("Couldn't make the worktree: {error:#}"));
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Delete Worktree: checks, asks, then has Git delete it. The checks
    /// can take a while in a big worktree or on a slow disk, so its row says
    /// they're running, and choosing Delete again doesn't ask twice.
    fn remove_worktree(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.project_of(&path).map(Path::to_path_buf) else {
            return;
        };
        if !self.removing.insert(path.clone()) {
            return;
        }
        let label = self.worktree_label(&path);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            Self::ask_and_remove(&this, &root, &path, &label, cx).await;
            let _ = this.update(cx, |this, cx| {
                this.removing.remove(&path);
                cx.notify();
            });
        })
        .detach();
    }

    async fn ask_and_remove(
        this: &WeakEntity<Self>,
        root: &Path,
        path: &Path,
        label: &str,
        cx: &mut AsyncWindowContext,
    ) {
        // What would make Git refuse, or go with the folder, is found
        // before anything is asked or stopped: agents mustn't be stopped
        // for a delete Git then won't do.
        let Some(check) = Self::check_removal(this, root, path, label, cx).await else {
            return;
        };
        // What its branch may have been merged into: the branch it was made
        // from, and the project's base.
        let Ok(bases) = this.read_with(cx, |this, _| {
            let project = this.project(root).and_then(Project::base).cloned();
            this.base_of(path)
                .into_iter()
                .chain(project)
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        let (task_root, task_path) = (root.to_path_buf(), path.to_path_buf());
        let task_bases = bases.clone();
        let branch = cx
            .background_spawn(async move { git::branch_of(&task_root, &task_path, &task_bases) })
            .await;
        let Some(delete_branch) =
            Self::confirm_delete(this, path, label, &check, branch.clone(), cx).await
        else {
            return;
        };
        // Asked before anything stops, so Cancel leaves everything running.
        // Its agents worked on while the prompt was up, so it's checked
        // again after each answer, until it would lose nothing that hasn't
        // been agreed to. The dialog named the commits on no branch.
        let mut agreed = RemovalCheck {
            loose: check.loose,
            ..RemovalCheck::default()
        };
        // Git refused though the checks found no reason it would.
        let mut refused = false;
        let mut stopped = false;
        loop {
            let Some(check) = Self::check_removal(this, root, path, label, cx).await else {
                if stopped {
                    let _ = this.update(cx, |this, cx| this.set_deleting(path, false, cx));
                }
                return;
            };
            if check.beyond(&agreed)
                && let Some(question) = check.needs_force(label)
            {
                // It isn't being deleted while this is up: it's read again,
                // and terminals can be opened in it, so they're stopped and
                // it's checked once more after.
                if std::mem::take(&mut stopped) {
                    let _ = this.update(cx, |this, cx| this.set_deleting(path, false, cx));
                }
                if !Self::confirm_force(this, &question, cx).await {
                    return;
                }
                agreed.add(check);
                continue;
            }
            let force = refused || check.forces();
            let mut loose = check.loose;
            if !stopped {
                Self::stop_terminals(this, path, cx).await;
                stopped = true;
                // With `--force`, Git deletes whatever is there, so what an
                // agent wrote up to the moment it stopped is looked for.
                // Without, Git looks itself, but not for commits that are
                // on no branch.
                if force {
                    continue;
                }
                let (task_root, task_path) = (root.to_path_buf(), path.to_path_buf());
                let last = cx
                    .background_spawn(async move {
                        let mut last = RemovalCheck::default();
                        last.read_entry(&task_root, &task_path).map(|()| last)
                    })
                    .await;
                if let Ok(last) = last {
                    if last.beyond(&agreed) {
                        continue;
                    }
                    loose = last.loose;
                }
            }
            let (task_root, task_path) = (root.to_path_buf(), path.to_path_buf());
            let result = cx
                .background_spawn(async move {
                    match loose {
                        Some(loose) => git::remove_detached(
                            &task_root,
                            &task_path,
                            force,
                            &loose.head,
                            &loose.holds,
                        ),
                        None => git::remove_worktree(&task_root, &task_path, force).map(|()| None),
                    }
                })
                .await;
            let error = match result {
                Ok(None) => break,
                Ok(Some(name)) => {
                    let _ = this.update(cx, |this, _| this.show_error(commits_kept(label, &name)));
                    break;
                }
                Err(error) => error,
            };
            // Not deleted after all: it's read again, and the prompt or
            // error below shows it as it is.
            stopped = false;
            let _ = this.update(cx, |this, cx| this.set_deleting(path, false, cx));
            let asked = RemovalCheck::refused(&error)
                .filter(|_| !force)
                .and_then(|check| Some((check.needs_force(label)?, check)));
            let Some((question, check)) = asked else {
                let _ = this.update(cx, |this, cx| {
                    this.show_error(format!("Couldn't delete {label}: {error:#}"));
                    cx.notify();
                });
                return;
            };
            if !Self::confirm_force(this, &question, cx).await {
                return;
            }
            agreed.add(check);
            refused = true;
        }
        let _ = this.update(cx, |this, cx| this.worktree_deleted(root, path, cx));
        if let Some(branch) = branch.filter(|_| delete_branch) {
            Self::delete_branch(this, root, branch, bases, cx).await;
        }
    }

    /// A worktree's folder is gone, and so is everything kept about it.
    fn worktree_deleted(&mut self, root: &Path, path: &Path, cx: &mut Context<Self>) {
        self.forget_worktree_state(path, cx);
        self.forget_saved_terminals(path, cx);
        self.refresh_project(root, cx);
        cx.notify();
    }

    /// Asks whether to delete a worktree. `None` for Cancel, else whether to
    /// delete its branch too. It's Heatblast's own dialog, as the system's
    /// have no checkbox.
    async fn confirm_delete(
        this: &WeakEntity<Self>,
        path: &Path,
        label: &str,
        check: &RemovalCheck,
        branch: Option<git::BranchTip>,
        cx: &mut AsyncWindowContext,
    ) -> Option<bool> {
        loop {
            let answer = this
                .update_in(cx, |this, window, cx| {
                    // Another dialog was opened during the checks: this one
                    // waits, rather than throw away what's typed there.
                    if this.modal.is_some() {
                        return None;
                    }
                    let (answer, answered) = oneshot::channel();
                    let mut stops: Vec<_> = check.lost_loose().into_iter().collect();
                    stops.extend(this.what_stops(|p| p == path, cx));
                    let focus = cx.focus_handle();
                    window.focus(&focus, cx);
                    this.open_modal(Modal::DeleteWorktree {
                        label: label.to_string(),
                        folder: crate::paths::display(path).to_string(),
                        ignored: check.ignored.clone(),
                        stops,
                        branch: branch.clone(),
                        delete_branch: false,
                        answer,
                        focus,
                        scroll: gpui::ScrollHandle::new(),
                    });
                    cx.notify();
                    Some(answered)
                })
                .ok()?;
            if let Some(answered) = answer {
                return answered.await.ok();
            }
            cx.background_executor()
                .timer(Duration::from_millis(200))
                .await;
        }
    }

    /// Delete, in the Delete Worktree dialog.
    fn delete_confirmed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.modal, Some(Modal::DeleteWorktree { .. })) {
            return;
        }
        if let Some(Modal::DeleteWorktree {
            delete_branch,
            answer,
            ..
        }) = self.modal.take()
        {
            let _ = answer.send(delete_branch);
        }
        self.close_modal(window, cx);
    }

    /// Checks or unchecks the Delete Worktree dialog's box.
    fn set_delete_branch(&mut self, on: bool, cx: &mut Context<Self>) {
        if let Some(Modal::DeleteWorktree { delete_branch, .. }) = &mut self.modal {
            *delete_branch = on;
            cx.notify();
        }
    }

    /// Deletes a deleted worktree's branch, `shown` as the dialog showed it.
    /// Commits made since, which the dialog didn't count, are asked about.
    async fn delete_branch(
        this: &WeakEntity<Self>,
        root: &Path,
        shown: git::BranchTip,
        bases: Vec<String>,
        cx: &mut AsyncWindowContext,
    ) {
        let mut shown = shown;
        // Looked at again after each answer, until it would lose nothing
        // that hasn't been agreed to.
        let now = loop {
            let (task_root, name) = (root.to_path_buf(), shown.name.clone());
            let task_bases = bases.clone();
            let now = cx
                .background_spawn(async move { git::branch_tip(&task_root, &name, &task_bases) })
                .await;
            // Already gone.
            let Some(now) = now else {
                return;
            };
            // Without a commit of its own it can lose more too, as when main
            // is reset to before the merge.
            let same = now.commit == shown.commit && lost_commits(&now) == lost_commits(&shown);
            let Some(lost) = lost_commits(&now).filter(|_| !same) else {
                break now;
            };
            let answer = this.update_in(cx, |_, window, cx| {
                window.prompt(
                    PromptLevel::Warning,
                    &format!("What deleting {} loses has changed", now.name),
                    Some(&format!("{lost} Cancel keeps the branch.")),
                    &["Delete Branch", "Cancel"],
                    cx,
                )
            });
            let Ok(answer) = answer else {
                return;
            };
            if answer.await != Ok(0) {
                return;
            }
            shown = now;
        };
        // Only as it was just found.
        let (task_root, tip) = (root.to_path_buf(), now.clone());
        let result = cx
            .background_spawn(async move { git::delete_branch(&task_root, &tip) })
            .await;
        match result {
            // Enough to bring it back: `git branch <name> <commit>`.
            Ok(()) => log::info!("deleted the branch {}, at {}", now.name, now.commit),
            Err(error) => {
                let _ = this.update(cx, |this, cx| {
                    this.show_error(format!(
                        "The worktree is deleted, but its branch {} isn't: {error:#}",
                        now.name
                    ));
                    cx.notify();
                });
            }
        }
    }

    /// Stops a worktree's terminals before it's deleted, and waits until
    /// their shells are gone, so nothing they ran is still writing in the
    /// folder. Its files stay open until the folder is gone, in case Git
    /// can't delete it.
    async fn stop_terminals(this: &WeakEntity<Self>, path: &Path, cx: &mut AsyncWindowContext) {
        let shells = this.update_in(cx, |this, window, cx| {
            let views: Vec<_> = this
                .sessions
                .get(path)
                .into_iter()
                .flat_map(|session| session.terminals().cloned())
                .collect();
            let shells: Vec<_> = views
                .iter()
                .filter_map(|view| view.update(cx, |view, _| view.watch_shell()))
                .collect();
            this.change_tabs(path, window, cx, |session| {
                session.retain(|item| !matches!(item, Item::Terminal { .. }));
            });
            this.set_deleting(path, true, cx);
            shells
        });
        if let Ok(shells) = shells {
            cx.background_spawn(async move { crate::terminal::wait_until_gone(shells) })
                .await;
        }
    }

    /// What stands in the way of deleting a worktree, read in the
    /// background. `None` if it's locked, having said so: Git won't do it.
    async fn check_removal(
        this: &WeakEntity<Self>,
        root: &Path,
        path: &Path,
        label: &str,
        cx: &mut AsyncWindowContext,
    ) -> Option<RemovalCheck> {
        let (task_root, task_path) = (root.to_path_buf(), path.to_path_buf());
        let check = cx
            .background_spawn(async move { RemovalCheck::read(&task_root, &task_path) })
            .await;
        let Some(reason) = &check.locked else {
            return Some(check);
        };
        let _ = this.update(cx, |this, cx| {
            this.show_error(locked_message(label, reason));
            cx.notify();
        });
        None
    }

    /// Asks a [`RemovalCheck::needs_force`] question. True for Delete Anyway.
    async fn confirm_force(
        this: &WeakEntity<Self>,
        (title, detail): &(String, String),
        cx: &mut AsyncWindowContext,
    ) -> bool {
        let answer = this.update_in(cx, |_, window, cx| {
            window.prompt(
                PromptLevel::Critical,
                title,
                Some(detail),
                &["Delete Anyway", "Cancel"],
                cx,
            )
        });
        match answer {
            Ok(answer) => answer.await == Ok(0),
            Err(_) => false,
        }
    }

    /// Marks a worktree as being deleted, or not any more. While it is, it
    /// isn't re-read, and its row says so in place of its counts.
    fn set_deleting(&mut self, path: &Path, deleting: bool, cx: &mut Context<Self>) {
        if deleting {
            self.deleting.insert(path.to_path_buf());
            self.queue.cancel(&Job::Worktree(path.to_path_buf()));
            self.triggers.remove(path);
        } else if self.deleting.remove(path) {
            self.refresh_worktree(path.to_path_buf(), None);
            self.run_jobs(cx);
        }
        cx.notify();
    }

    fn push(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        // It could go to `origin` by the old name, and the new one track that.
        if self.is_being_renamed(&path) {
            let name = self.worktree_title(&path);
            self.show_error(format!("{name} is being renamed. Push again after that."));
            cx.notify();
            return;
        }
        if !self.pushing.insert(path.clone()) {
            return;
        }
        // Named in full: it stays up wherever you go meanwhile, and worktrees
        // of different projects often share a branch name.
        let name = self.worktree_title(&path);
        self.notice = Some(Notice {
            text: format!("{name}: pushing…").into(),
            is_error: false,
            command: None,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let result = cx
                .background_spawn(async move { git::push(&task_path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pushing.remove(&path);
                // The commits ahead change with the push. Off screen, it's
                // read when it's next shown.
                if this.diff_on_screen(&path) {
                    this.load_diff(&path, cx);
                }
                this.notice = Some(match result {
                    Ok(_) => Notice {
                        text: format!("{name}: pushed to origin.").into(),
                        is_error: false,
                        command: None,
                    },
                    Err(error) => Notice {
                        text: format!("{name}: couldn't push: {error:#}").into(),
                        is_error: true,
                        command: None,
                    },
                });
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- Terminals ----------

    fn open_terminal(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        self.open_terminal_in(path, Place::Here, window, cx);
    }

    fn open_terminal_in(
        &mut self,
        path: &Path,
        place: Place,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Saved ones come back first, so the new one follows them.
        self.restore_terminals(path, window, cx);
        // The pane used last now, not once the shell has started: the other
        // may be the one used by then.
        let place = match self.sessions.get(path) {
            Some(session) if place == Place::Here && session.split.is_some() => {
                Place::In(session.side_of(session.active))
            }
            _ => place,
        };
        // The shell starts in the background, with its history set up
        // there, since both touch the disk, as restored shells do.
        let folder = self.saves.history_folder.clone();
        let worktree = path.to_path_buf();
        cx.spawn_in(window, async move |this, cx| {
            let cwd = worktree.clone();
            let started = cx
                .background_spawn(async move {
                    let history = terminal::ShellHistory::open(&folder, None);
                    terminal::spawn(&cwd, Some(history))
                        .map(|shell| restore::PendingShell(Some(shell)))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if place == Place::Beside
                    && let Some(session) = this.sessions.get_mut(&worktree)
                {
                    session.splitting = false;
                }
                match started {
                    Ok(mut shell) => {
                        // A worktree deleted meanwhile gets none; the shell
                        // is hung up as `shell` goes.
                        if this.worktree(&worktree).is_some()
                            || this.sessions.contains_key(&worktree)
                        {
                            let spawned = shell.0.take().expect("a new shell");
                            this.attach_new_terminal(&worktree, place, spawned, window, cx);
                        }
                    }
                    Err(error) => {
                        this.show_error(format!("Couldn't start a terminal: {error:#}"));
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    /// Adds a tab for a new terminal's shell, started by `open_terminal`.
    fn attach_new_terminal(
        &mut self,
        path: &Path,
        place: Place,
        spawned: terminal::Spawned,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let view = self.terminal_view(spawned, window, cx);
        let session = self
            .sessions
            .entry(path.to_path_buf())
            .or_insert_with(Session::new);
        session.terminals_opened = session.terminals_opened.saturating_add(1);
        let number = session.terminals_opened;
        let item = Item::Terminal { view, number };
        let ix = match place {
            Place::Here => session.insert(item),
            Place::In(side) => session.insert_in(side, item),
            Place::Beside => session.insert_beside(item),
        };
        session.reveal_tab(ix);
        self.saves.own(path);
        // Saved now, not at the next tick, so after a crash it comes back,
        // with whatever its history holds by then.
        self.save_terminals(false, cx);
        // Started a moment after it was asked for: it takes the keyboard
        // only if its worktree is still the one shown, and not from a dialog
        // opened meanwhile, which gives it back as it closes.
        self.focus_shown_tab(path, window, cx);
        cx.notify();
    }

    /// A view for a shell just started, wired to close its tab when it ends
    /// and to mark its worktree when it rings.
    fn terminal_view(
        &mut self,
        spawned: terminal::Spawned,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<TerminalView> {
        let view = cx.new(|cx| TerminalView::new(spawned, window, cx));
        cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
            TerminalEvent::Exited => {
                let item = Item::Terminal {
                    view: view.clone(),
                    number: 0,
                };
                this.remove_item(&item, window, cx)
            }
            TerminalEvent::Bell => {
                if let Some(session) = this.session_of(view) {
                    session.bell = true;
                }
                cx.notify();
            }
        })
        .detach();
        view
    }

    /// Opens a worktree's file in a tab, or shows the tab it's already in.
    fn open_file(
        &mut self,
        worktree: &Path,
        file: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = worktree.join(file);
        let open = self.sessions.get(worktree).and_then(|session| {
            session.items.iter().position(
                |item| matches!(item, Item::Editor(editor) if editor.read(cx).path() == path),
            )
        });
        if let Some(ix) = open {
            self.activate(worktree, ix, window, cx);
            return;
        }
        let editor = cx.new(|cx| FileEditor::new(path, window, cx));
        cx.subscribe(&editor, |_, _, _: &EditorEvent, cx| cx.notify())
            .detach();
        let focus = editor.read(cx).focus_handle(cx);
        let session = self
            .sessions
            .entry(worktree.to_path_buf())
            .or_insert_with(Session::new);
        let ix = session.insert(Item::Editor(editor));
        session.reveal_tab(ix);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// The selected worktree's file tree, if it's been made.
    fn selected_tree(&self) -> Option<(PathBuf, Entity<FileTree>)> {
        let worktree = self.selected.clone()?;
        let tree = self.sessions.get(&worktree)?.tree.as_ref()?.0.clone();
        Some((worktree, tree))
    }

    /// New File or New Folder from the FILES panel's buttons: a name
    /// field where the tree's menu would put it.
    fn new_entry(&mut self, kind: NewEntry, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((_, tree)) = self.selected_tree() {
            tree.update(cx, |tree, cx| tree.start_new(kind, window, cx));
        }
    }

    /// Makes or renames what was typed in `worktree`'s tree, off the UI
    /// thread, and tells the tree how it went: a problem is said under its
    /// name field, which stays to fix it.
    fn apply_name(
        &mut self,
        worktree: PathBuf,
        action: NameAction,
        path: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let moving = if let NameAction::Rename(from) = &action {
            self.editors_of(&worktree, std::slice::from_ref(from), cx)
        } else {
            Vec::new()
        };
        if moving.iter().any(|editor| !editor.read(cx).can_move()) {
            self.name_failed(
                &worktree,
                "A file is being saved. Try the rename again when it finishes.".into(),
                window,
                cx,
            );
            return;
        }
        for editor in &moving {
            editor.update(cx, |editor, cx| editor.set_moving(true, cx));
        }
        cx.spawn_in(window, async move |this, cx| {
            let (root, target, task_action) = (worktree.clone(), path.clone(), action.clone());
            let result = cx
                .background_spawn(async move {
                    match &task_action {
                        NameAction::New(NewEntry::File) => {
                            file_ops::create_file(&root, &target).map(|()| None)
                        }
                        NameAction::New(NewEntry::Folder) => {
                            file_ops::create_folder(&root, &target).map(|()| None)
                        }
                        NameAction::Rename(from) => {
                            file_ops::rename(&root, from, &target).map(Some)
                        }
                    }
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                match result {
                    Ok(renamed) => {
                        this.follow_renames(&worktree, renamed.as_slice(), cx);
                        this.name_applied(&worktree, &action, &path, window, cx)
                    }
                    Err(failure) => this.name_failed(&worktree, format!("{failure:#}"), window, cx),
                }
                for editor in moving {
                    editor.update(cx, |editor, cx| editor.set_moving(false, cx));
                }
            });
        })
        .detach();
    }

    fn tree_of(&self, worktree: &Path) -> Option<Entity<FileTree>> {
        let (tree, _) = self.sessions.get(worktree)?.tree.as_ref()?;
        Some(tree.clone())
    }

    fn name_failed(
        &mut self,
        worktree: &Path,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.tree_of(worktree) {
            Some(tree) => tree.update(cx, |tree, cx| tree.edit_finished(Err(error), window, cx)),
            None => self.show_error(error),
        }
        cx.notify();
    }

    /// After making or renaming `path`: the tree shows it selected. A new
    /// file opens in a tab, ready to type in; anything else leaves the
    /// keyboard with the tree. If another worktree is shown by then, a
    /// notice says it's done instead.
    fn name_applied(
        &mut self,
        worktree: &Path,
        action: &NameAction,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.selected.as_deref() == Some(worktree);
        let tree = self.tree_of(worktree);
        let focused = tree
            .as_ref()
            .is_some_and(|tree| tree.read(cx).contains_focus(window, cx));
        if let Some(tree) = &tree {
            tree.update(cx, |tree, cx| {
                tree.edit_finished(Ok(path.to_path_buf()), window, cx)
            });
        }
        self.invalidate_file_list(worktree, cx);
        if !current {
            self.notice = Some(Notice {
                text: format!("{} is ready.", crate::paths::display(&worktree.join(path))).into(),
                is_error: false,
                command: None,
            });
            cx.notify();
            return;
        }
        // Only if the keyboard was still in the tree: a click away that
        // made it may have gone to a terminal, which keeps it.
        match (action, tree) {
            (NameAction::New(NewEntry::File), _) if self.modal.is_none() && focused => {
                self.open_file(worktree, path, window, cx)
            }
            (_, Some(tree)) if self.modal.is_none() && focused => {
                let focus = tree.read(cx).focus_handle(cx);
                window.focus(&focus, cx);
            }
            _ => {}
        }
        cx.notify();
    }

    /// The tabs, in any worktree, of `paths` in `worktree` or anything in
    /// them, those opened through a link to their folder too. A link among
    /// `paths` is only itself, not what it points to.
    fn editors_of(&self, worktree: &Path, paths: &[PathBuf], cx: &App) -> Vec<Entity<FileEditor>> {
        let mut editors = self.sessions.values().flat_map(Session::editors).peekable();
        if editors.peek().is_none() {
            return Vec::new();
        }
        // Thousands of files are in a few folders, so few are looked up.
        let mut folders: HashMap<&Path, Option<PathBuf>> = HashMap::new();
        let mut places: HashSet<PathBuf> = HashSet::new();
        for path in paths {
            places.insert(worktree.join(path));
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name())
                && let Some(folder) = folders
                    .entry(parent)
                    .or_insert_with(|| crate::paths::worktree_folder(worktree, parent).ok())
            {
                places.insert(folder.join(name));
            }
        }
        editors
            .filter(|editor| {
                let paths = editor.read(cx).paths();
                let mut above = paths.iter().flat_map(|path| path.ancestors());
                above.any(|path| places.contains(path))
            })
            .cloned()
            .collect()
    }

    /// Tabs of what was renamed in `worktree`, or of anything in it, follow
    /// it, those opened through a link to its folder too: saved at the old
    /// path, they would bring the old file back.
    fn follow_renames(
        &mut self,
        worktree: &Path,
        renamed: &[file_ops::Renamed],
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(worktree) else {
            return;
        };
        let places: HashMap<PathBuf, &Path> = renamed
            .iter()
            .flat_map(|done| {
                let to = done.to.as_path();
                [
                    (worktree.join(&done.from), to),
                    (done.real_from.clone(), to),
                ]
            })
            .collect();
        for editor in session.editors() {
            let moved = editor.read(cx).paths().iter().find_map(|path| {
                let (was, to) = path
                    .ancestors()
                    .find_map(|above| Some((above, places.get(above)?)))?;
                let to = worktree.join(to);
                match path.strip_prefix(was) {
                    Ok(rest) if !rest.as_os_str().is_empty() => Some(to.join(rest)),
                    _ => Some(to),
                }
            });
            if let Some(moved) = moved {
                editor.update(cx, |editor, cx| editor.moved_to(moved, cx));
            }
        }
    }

    /// Moves `paths` into `folder`, all in `worktree`, off the UI thread.
    /// Their tabs follow, edits and all; until it's done they aren't saved,
    /// so a save can't put a file back where it was.
    fn move_files(
        &mut self,
        worktree: PathBuf,
        paths: Vec<PathBuf>,
        folder: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let moving = self.editors_of(&worktree, &paths, cx);
        if moving.iter().any(|editor| !editor.read(cx).can_move()) {
            self.show_error("A file is being saved. Try the move again when it finishes.");
            cx.notify();
            return;
        }
        for editor in &moving {
            editor.update(cx, |editor, cx| editor.set_moving(true, cx));
        }
        cx.spawn(async move |this, cx| {
            let root = worktree.clone();
            let done = cx
                .background_spawn(async move { file_ops::move_into(&root, &paths, &folder) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.follow_renames(&worktree, &done.moved, cx);
                if let Some(tree) = this.tree_of(&worktree) {
                    tree.update(cx, |tree, cx| tree.moved(&done.moved, cx));
                }
                if let Some(error) = done.error {
                    this.show_error(format!("{error:#}"));
                }
                for editor in moving {
                    editor.update(cx, |editor, cx| editor.set_moving(false, cx));
                }
                this.invalidate_file_list(&worktree, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Moves `paths` in `worktree` to the Trash, after asking once. Tabs
    /// showing them, or what was in them, close, unless they hold edits:
    /// those stay, saying the file was deleted, and saving puts it back.
    fn trash_files(
        &mut self,
        worktree: &Path,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        /// How many the dialog names.
        const NAMED: usize = 10;
        let trash = file_ops::TRASH;
        let (title, detail) = if let [path] = paths.as_slice() {
            let is_dir = std::fs::symlink_metadata(worktree.join(path)).is_ok_and(|m| m.is_dir());
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let shown = crate::paths::display(path);
            if is_dir {
                (
                    format!("Move the folder {name} to the {trash}?"),
                    format!("{shown} and everything in it. You can put it back from the {trash}."),
                )
            } else {
                (
                    format!("Move {name} to the {trash}?"),
                    format!("{shown}. You can put it back from the {trash}."),
                )
            }
        } else {
            let mut lines: Vec<String> = paths
                .iter()
                .take(NAMED)
                .map(|path| crate::paths::display(path))
                .collect();
            if paths.len() > NAMED {
                lines.push(format!("and {} more", paths.len() - NAMED));
            }
            (
                format!("Move {} items to the {trash}?", paths.len()),
                format!(
                    "{}\n\nFolders go with everything in them. You can put them back from the {trash}.",
                    lines.join("\n")
                ),
            )
        };
        let confirm = format!("Move to {trash}");
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &[confirm.as_str(), "Cancel"],
            cx,
        );
        let worktree = worktree.to_path_buf();
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let (root, asked) = (worktree.clone(), paths.len());
            let (gone, error) = cx
                .background_spawn(async move {
                    let mut gone = Vec::new();
                    for path in paths {
                        match file_ops::trash(&root, &path) {
                            Ok(()) => gone.push(path),
                            Err(error) => return (gone, Some(error)),
                        }
                    }
                    (gone, None)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(error) = error {
                    this.show_error(if asked == 1 {
                        format!("{error:#}")
                    } else {
                        format!(
                            "{} of {asked} went to the {trash}, then it stopped: {error:#}",
                            gone.len()
                        )
                    });
                }
                cx.notify();
                if gone.is_empty() {
                    return;
                }
                let full: Vec<PathBuf> = gone.iter().map(|path| worktree.join(path)).collect();
                let was_in = |editor: &Entity<FileEditor>, cx: &App| {
                    let path = editor.read(cx).path();
                    full.iter().any(|gone| path.starts_with(gone))
                };
                let closing: Vec<Item> = this
                    .sessions
                    .get(&worktree)
                    .map(|session| {
                        session
                            .items
                            .iter()
                            .filter(|item| {
                                matches!(item, Item::Editor(editor)
                                    if was_in(editor, cx) && !editor.read(cx).is_dirty())
                            })
                            .cloned()
                            .collect()
                    })
                    .unwrap_or_default();
                for item in closing {
                    this.remove_item(&item, window, cx);
                }
                if let Some(session) = this.sessions.get(&worktree) {
                    if let Some((tree, _)) = &session.tree {
                        tree.update(cx, |tree, cx| tree.files_changed(&gone, cx));
                    }
                    for editor in session
                        .editors()
                        .filter(|editor| was_in(editor, cx))
                        .cloned()
                        .collect::<Vec<_>>()
                    {
                        editor.update(cx, |editor, cx| editor.check_disk(cx));
                    }
                }
                this.invalidate_file_list(&worktree, cx);
            });
        })
        .detach();
    }

    fn session_of(&mut self, view: &Entity<TerminalView>) -> Option<&mut Session> {
        self.sessions
            .values_mut()
            .find(|s| s.terminals().any(|t| t == view))
    }

    /// Changes the tabs of `worktree` by `change`. Every change of which
    /// tab is shown comes through here, so what's shown is never stale: a
    /// tab that comes on screen in the worktree shown gets the keyboard,
    /// unless a dialog has it, and a diff that comes on screen is read
    /// again, since nothing kept it current while hidden.
    fn change_tabs<R>(
        &mut self,
        worktree: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl FnOnce(&mut Session) -> R,
    ) -> Option<R> {
        let diff_was_shown = self.diff_on_screen(worktree);
        let session = self.sessions.get_mut(worktree)?;
        let before = session.active_item().cloned();
        let was_split = session.split.is_some();
        let result = change(session);
        let after = session.active_item().cloned();
        // The rows of tabs aren't where they were, nor scrolled as they were.
        if was_split != session.split.is_some() {
            session.reveal_shown();
        }
        debug_assert!(session.is_sound(), "the split doesn't fit the tabs");
        let moved = match (&before, &after) {
            (Some(a), Some(b)) => !a.is(b),
            (None, None) => false,
            _ => true,
        };
        if moved && self.selected.as_deref() == Some(worktree) && self.modal.is_none() {
            let focus = after.and_then(|item| item.focus_handle(cx));
            window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        }
        if !diff_was_shown && self.diff_on_screen(worktree) {
            self.load_diff(worktree, cx);
        }
        cx.notify();
        Some(result)
    }

    /// Shows a tab, and focuses what's in it.
    fn activate(
        &mut self,
        worktree: &Path,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.change_tabs(worktree, window, cx, |session| {
            let item = session.items.get(ix).cloned()?;
            session.show(ix);
            session.reveal_tab(ix);
            Some(item)
        });
        // Clicking the tab that's shown gives it the keyboard too.
        if let Some(Some(item)) = shown {
            let focus = item.focus_handle(cx);
            window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        }
    }

    fn step_tab(&mut self, step: isize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        let Some(session) = self.sessions.get(&path) else {
            return;
        };
        let len = session.items.len() as isize;
        if len == 0 {
            return;
        }
        let ix = (session.active as isize + step).rem_euclid(len) as usize;
        self.activate(&path, ix, window, cx);
    }

    /// Takes away `item`, from whichever worktree has it. Dropping a
    /// terminal's view stops its PTY thread, which hangs up on the shell.
    fn remove_item(&mut self, item: &Item, window: &mut Window, cx: &mut Context<Self>) {
        let found = self.sessions.iter().find_map(|(path, session)| {
            session
                .items
                .iter()
                .position(|i| i.is(item))
                .map(|ix| (path.clone(), ix))
        });
        if let Some((worktree, ix)) = found {
            self.remove_item_at(&worktree, ix, window, cx);
        }
    }

    /// A worktree Git no longer lists goes once its last tab does.
    fn forget_if_gone(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        let gone = self.worktree(worktree).is_some_and(|w| w.gone);
        let empty = self
            .sessions
            .get(worktree)
            .is_none_or(|s| s.items.is_empty());
        if gone && empty {
            self.forget_worktree(worktree, cx);
        }
    }

    fn forget_worktree(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        self.forget_worktree_state(worktree, cx);
        for project in &mut self.projects {
            project.worktrees.retain(|w| w.entry.path != worktree);
        }
        cx.notify();
    }

    /// Forgets everything kept about a worktree that's going: its tabs,
    /// diff and tree, refreshes waiting for it, what it ignores, whether it's
    /// being deleted, pushed or renamed, its star, and the selection. Every way a
    /// worktree goes comes here, so none leaves part of it behind. Its row
    /// and its saved terminals are for the caller: a worktree Git stopped
    /// listing keeps both while it has tabs.
    fn forget_worktree_state(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        self.sessions.remove(worktree);
        self.queue.cancel(&Job::Worktree(worktree.to_path_buf()));
        self.triggers.remove(worktree);
        self.ignored_dirs.remove(worktree);
        self.deleting.remove(worktree);
        self.pushing.remove(worktree);
        self.forget_star(worktree, cx);
        if self.worktree_menu.as_deref() == Some(worktree) {
            self.worktree_menu = None;
        }
        if self.renaming_of(worktree).is_some() {
            self.renaming = None;
        }
        if self.selected.as_deref() == Some(worktree) {
            self.selected = None;
        }
    }

    /// Closes a gone worktree's tabs, after asking if that stops or loses
    /// anything.
    fn close_gone_worktree(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // Git may list it again meanwhile: then it isn't closed after all.
        if !self.worktree(&path).is_some_and(|w| w.gone) {
            return;
        }
        let counts = self.stop_counts(|p| p == path, cx);
        let stops = self.what_would_stop(|p| p == path, cx);
        if stops.is_empty() {
            self.forget_worktree(&path, cx);
            return;
        }
        let label = self.worktree_label(&path);
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Close {label}'s tabs?"),
            Some(&format!("Git no longer has this worktree.{stops}")),
            &["Close", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                // While the prompt was up, it may have come back, or more
                // may have started there than was said: ask again then.
                let now = this.stop_counts(|p| p == path, cx);
                if now.0 > counts.0 || now.1 > counts.1 {
                    this.close_gone_worktree(path, window, cx);
                } else if this.worktree(&path).is_some_and(|w| w.gone) {
                    this.forget_worktree(&path, cx);
                }
            });
        })
        .detach();
    }

    /// Takes away a worktree's tab.
    fn remove_item_at(
        &mut self,
        worktree: &Path,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.change_tabs(worktree, window, cx, |session| session.remove(ix));
        self.forget_if_gone(worktree, cx);
    }

    /// Closes a tab, asking first if that would stop a program or lose
    /// edits.
    fn close_item(
        &mut self,
        worktree: &Path,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(item) = self
            .sessions
            .get(worktree)
            .and_then(|s| s.items.get(ix))
            .cloned()
        else {
            return;
        };
        match item.clone() {
            // Each worktree has its own; this one's goes.
            Item::Local | Item::Since => self.remove_item_at(worktree, ix, window, cx),
            Item::Terminal { view, .. } => {
                if !view.read(cx).has_running_process() {
                    self.remove_item(&item, window, cx);
                    return;
                }
                let detail = match view.read(cx).title() {
                    Some(title) => {
                        format!("“{title}” is still running. Closing the terminal stops it.")
                    }
                    None => {
                        "A program is still running in it. Closing the terminal stops it.".into()
                    }
                };
                let answer = window.prompt(
                    PromptLevel::Warning,
                    "Close this terminal?",
                    Some(&detail),
                    &["Close", "Cancel"],
                    cx,
                );
                cx.spawn_in(window, async move |this, cx| {
                    if answer.await == Ok(0) {
                        let _ = this
                            .update_in(cx, |this, window, cx| this.remove_item(&item, window, cx));
                    }
                })
                .detach();
            }
            Item::Editor(editor) => {
                if !editor.read(cx).is_dirty() {
                    self.remove_item(&item, window, cx);
                    return;
                }
                let answer = window.prompt(
                    PromptLevel::Warning,
                    &format!("Save the changes to {}?", editor.read(cx).name()),
                    Some("They're lost if you don't save them."),
                    &["Save", "Don't Save", "Cancel"],
                    cx,
                );
                cx.spawn_in(window, async move |this, cx| {
                    let answer = answer.await;
                    let discard = answer == Ok(1);
                    let close = match answer {
                        Ok(0) => editor.update(cx, |editor, cx| editor.save(cx)).await,
                        Ok(1) => true,
                        _ => false,
                    };
                    if close {
                        let _ = this.update_in(cx, |this, window, cx| {
                            if discard || !editor.read(cx).is_dirty() {
                                this.remove_item(&item, window, cx);
                            }
                        });
                    }
                })
                .detach();
            }
        }
    }

    fn close_active_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        if let Some(session) = self.sessions.get(&path)
            && !session.items.is_empty()
        {
            let ix = session.active;
            self.close_item(&path, ix, window, cx);
        }
    }

    /// Puts a dragged tab where it was dropped: on another, or after the
    /// last one of a pane.
    fn drop_tab(
        &mut self,
        dragged: &DraggedTab,
        onto: DropOnto,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let worktree = &dragged.worktree;
        let Some(from) = self.tab_position(worktree, &dragged.item) else {
            return;
        };
        let to = match &onto {
            DropOnto::Tab(item) => self.tab_position(worktree, item),
            DropOnto::End(_) => None,
        };
        self.change_tabs(worktree, window, cx, |session| {
            let across = session.split;
            match (onto, to) {
                (DropOnto::End(side), _) => session.move_to_end(from, side),
                (DropOnto::Tab(_), Some(to)) => session.move_item(from, to),
                (DropOnto::Tab(_), None) => {}
            }
            if across != session.split {
                session.reveal_shown();
            }
        });
        // Pressing the tab took the keyboard from what's shown.
        self.focus_shown_tab(worktree, window, cx);
    }

    /// Where `item` is among the worktree's tabs now. A tab's buttons hold
    /// the tab itself, not where it was drawn: a tab can open, close or
    /// move between drawing and a click, and the click must not land on
    /// whatever took its place.
    fn tab_position(&self, worktree: &Path, item: &Item) -> Option<usize> {
        self.sessions
            .get(worktree)?
            .items
            .iter()
            .position(|other| other.is(item))
    }

    /// Shows the tab `item`, if it's still open.
    fn activate_tab(
        &mut self,
        worktree: &Path,
        item: &Item,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.tab_position(worktree, item) {
            self.activate(worktree, ix, window, cx);
        }
    }

    /// Closes the tab `item`, if it's still open: its × or a middle click.
    fn close_tab(
        &mut self,
        worktree: &Path,
        item: &Item,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(ix) = self.tab_position(worktree, item) {
            self.close_item(worktree, ix, window, cx);
        }
        // The press took the keyboard from the tab shown, which may not be
        // the one closed.
        if self.focus_handle.is_focused(window) {
            self.focus_shown_tab(worktree, window, cx);
        }
    }

    /// How many terminals in the worktrees `include` picks are running a
    /// program: what every "this stops N terminals" prompt counts.
    fn running_in(&self, include: impl Fn(&Path) -> bool, cx: &App) -> usize {
        self.sessions
            .iter()
            .filter(|(path, _)| include(path))
            .flat_map(|(_, s)| s.terminals())
            .filter(|t| t.read(cx).has_running_process())
            .count()
    }

    /// The files with unsaved edits in the worktrees `include` picks.
    fn dirty_in(&self, include: impl Fn(&Path) -> bool, cx: &App) -> Vec<Entity<FileEditor>> {
        self.sessions
            .iter()
            .filter(|(path, _)| include(path))
            .flat_map(|(_, s)| s.dirty_editors(cx))
            .collect()
    }

    /// How many terminals running a program, and files with unsaved edits,
    /// closing the worktrees `include` picks would stop or lose.
    fn stop_counts(&self, include: impl Fn(&Path) -> bool, cx: &App) -> (usize, usize) {
        (
            self.running_in(&include, cx),
            self.dirty_in(&include, cx).len(),
        )
    }

    /// What closing the worktrees `include` picks would stop or lose, in
    /// words, to follow another sentence, or nothing.
    fn what_would_stop(&self, include: impl Fn(&Path) -> bool, cx: &App) -> String {
        self.what_stops(include, cx)
            .iter()
            .map(|stop| format!(" {stop}"))
            .collect()
    }

    /// The same, as a sentence for each.
    fn what_stops(&self, include: impl Fn(&Path) -> bool, cx: &App) -> Vec<String> {
        let mut stops = Vec::new();
        let (running, unsaved) = self.stop_counts(include, cx);
        if running > 0 {
            stops.push(format!(
                "{} running a program will be stopped.",
                plural(running, "terminal")
            ));
        }
        if unsaved > 0 {
            stops.push(format!(
                "{} with unsaved changes will be closed without saving.",
                plural(unsaved, "file")
            ));
        }
        stops
    }

    /// Quits, after asking if need be. Every way of quitting comes here or
    /// to `confirm_quit`: Cmd-Q and the menu with or without a window shown,
    /// and macOS quitting the app (`quit.rs`).
    pub fn request_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A prompt on a minimized window wouldn't be seen.
        window.activate_window();
        if self.confirm_quit(window, cx) {
            crate::quit::quit(cx);
        }
    }

    /// Asks before quitting while agents are still running or files have
    /// edits that aren't saved. True when there's nothing to ask, or it was
    /// asked already; otherwise it asks, and quits if told to.
    fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.quit_confirmed {
            self.save_before_quit(cx);
            crate::quit::allow();
            return true;
        }
        let busy = self.running_in(|_| true, cx);
        let dirty = self.dirty_in(|_| true, cx);
        if busy == 0 && dirty.is_empty() {
            self.save_before_quit(cx);
            crate::quit::allow();
            return true;
        }
        let running = (busy > 0).then(|| {
            format!(
                "{} running a program, such as a coding agent. Quitting stops {}.",
                if busy == 1 {
                    "1 terminal is".to_string()
                } else {
                    format!("{busy} terminals are")
                },
                if busy == 1 { "it" } else { "them" }
            )
        });
        let answer = if dirty.is_empty() {
            window.prompt(
                PromptLevel::Warning,
                "Quit Heatblast?",
                running.as_deref(),
                &["Quit", "Cancel"],
                cx,
            )
        } else {
            let mut detail = format!(
                "{} unsaved changes.",
                if dirty.len() == 1 {
                    "1 file has".to_string()
                } else {
                    format!("{} files have", dirty.len())
                }
            );
            if let Some(running) = &running {
                detail.push(' ');
                detail.push_str(running);
            }
            window.prompt(
                PromptLevel::Warning,
                "Save your changes before quitting?",
                Some(&detail),
                &["Save and Quit", "Quit Without Saving", "Cancel"],
                cx,
            )
        };
        cx.spawn(async move |this, cx| {
            let answer = answer.await;
            let discard = answer == Ok(1) && !dirty.is_empty();
            let quit = match answer {
                Ok(0) if !dirty.is_empty() => {
                    let mut saved = true;
                    for editor in &dirty {
                        // One at a time: each can ask about its own file.
                        if !editor.update(cx, |editor, cx| editor.save(cx)).await {
                            saved = false;
                            break;
                        }
                    }
                    saved
                }
                Ok(0) => true,
                Ok(1) => !dirty.is_empty(),
                _ => false,
            };
            let reached = this.update_in(cx, |this, window, cx| {
                if !quit {
                    crate::quit::cancelled(cx);
                    return;
                }
                // Edited again while it was saved: ask again, rather than
                // quietly staying open after Save and Quit.
                if !discard && !this.dirty_in(|_| true, cx).is_empty() {
                    this.request_quit(window, cx);
                    return;
                }
                this.quit_confirmed = true;
                // Before the terminals stop, so what they show is saved.
                this.save_before_quit(cx);
                crate::quit::quit(cx);
            });
            // The window went meanwhile; a quit macOS is waiting on mustn't
            // wait for ever.
            if reached.is_err() {
                cx.update(crate::quit::cancelled);
            }
        })
        .detach();
        false
    }

    // ---------- Changes ----------

    /// Reads the worktree's changes again: the uncommitted ones and the
    /// review since its base, from one copy of the index. One read at a
    /// time; one asked for meanwhile runs after it. None while an action
    /// runs there, which reads again when it's done.
    fn load_diff(&mut self, path: &Path, cx: &mut Context<Self>) {
        let base = self.base_of(path);
        let base_note = self.base_note(path).map(str::to_string);
        // Only a worktree that's been shown has a diff to load: a refresh
        // arriving while one is deleted mustn't bring back its session.
        let Some(session) = self.sessions.get_mut(path) else {
            return;
        };
        if session.scm.running {
            return;
        }
        if !session.diff.reading.start() {
            return;
        }
        let since_expanded = session.diff.expanded.clone();
        let local_expanded = session.local.expanded.clone();
        // The first time, a diff shows as plain text while it's coloured.
        // After that it's coloured before it replaces the one on screen,
        // mostly from the cache, so it doesn't flash plain as agents work.
        let colour = |d: &DiffState| {
            let now = d.load != Load::Never && !d.colors.is_empty();
            (now, d.color_cache.clone())
        };
        let ((since_now, since_cache), (local_now, local_cache)) =
            (colour(&session.diff), colour(&session.local));
        let actions_done = session.scm.actions_done;
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let (task_path, task_base) = (path.clone(), base.clone());
            let result = cx
                .background_spawn(async move {
                    let read = scm::read(
                        &task_path,
                        task_base.as_deref(),
                        &since_expanded,
                        &local_expanded,
                        diff::Limits::DEFAULT,
                    )?;
                    let since = read.since.map(|since| {
                        let rows = build_rows(&since.files, None);
                        let colors = since_now
                            .then(|| diff::syntax_colors(&task_path, &since.files, &since_cache));
                        (since, rows, colors)
                    });
                    let local_rows = build_rows(&read.local.files, Some(read.local.staged));
                    let local_colors = local_now
                        .then(|| diff::syntax_colors(&task_path, &read.local.files, &local_cache));
                    anyhow::Ok((since, read.local, local_rows, local_colors))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&path) else {
                    return;
                };
                let again = session.diff.reading.finish();
                // An action finished, or started, while this read: it may
                // show files as they were before it, so it's read again.
                if session.scm.running || session.scm.actions_done != actions_done {
                    this.load_diff(&path, cx);
                    return;
                }
                let mut colour_later = Vec::new();
                let mut statuses = None;
                match result {
                    Ok((since, local, local_rows, local_colors)) => {
                        session.diff.base = base.as_deref().map(|b| git::short_ref(b).to_string());
                        match since {
                            Ok((since, rows, colors)) => {
                                statuses = Some(Arc::new(since.statuses()));
                                session.diff.problem = since.compared.problem.or(base_note);
                                if take_files(&mut session.diff, since.files, 0, rows, colors) {
                                    colour_later.push(Review::Since);
                                }
                            }
                            Err(error) => {
                                session.diff.load = Load::Failed(
                                    format!("Couldn't compare branches. {error:#}").into(),
                                );
                                session.diff.problem = None;
                            }
                        }
                        session.scm.status = local.status;
                        if take_files(
                            &mut session.local,
                            local.files,
                            local.staged,
                            local_rows,
                            local_colors,
                        ) {
                            colour_later.push(Review::Local);
                        }
                        session.scm.read_landed(&session.local);
                    }
                    Err(error) => {
                        let failed = Load::Failed(format!("{error:#}").into());
                        session.diff.load = failed.clone();
                        session.local.load = failed;
                    }
                }
                session.rebuild_panel();
                if let Some(statuses) = statuses {
                    this.set_files(&path, Some(statuses), cx);
                }
                for review in colour_later {
                    this.color_diff(&path, review, cx);
                }
                if again {
                    this.load_diff(&path, cx);
                }
                this.reveal_in_diff(&path, Review::Since);
                this.reveal_in_diff(&path, Review::Local);
                cx.notify();
            });
        })
        .detach();
    }

    /// Highlights a diff on screen in the background. One job at a time per
    /// review: passes run at once would each start from an empty cache, and
    /// all but the last be thrown away. One asked for while another runs
    /// runs after it, for the newest diff.
    fn color_diff(&mut self, path: &Path, review: Review, cx: &mut Context<Self>) {
        let Some(diff) = self.sessions.get_mut(path).map(|s| s.review_mut(review)) else {
            return;
        };
        if !diff.coloring.start() {
            return;
        }
        let (files, cache, generation) = (
            diff.files.clone(),
            diff.color_cache.clone(),
            diff.generation,
        );
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let colors = cx
                .background_spawn(async move { diff::syntax_colors(&task_path, &files, &cache) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(diff) = this.sessions.get_mut(&path).map(|s| s.review_mut(review)) else {
                    return;
                };
                let again = diff.coloring.finish();
                if diff.generation == generation {
                    diff.colors = Arc::new(colors);
                    cx.notify();
                } else if again || diff.colors.is_empty() {
                    this.color_diff(&path, review, cx);
                }
            });
        })
        .detach();
    }

    // ---------- Settings ----------

    /// Go to File: the list read last is searched at once, and read again in
    /// the background when files may have come or gone since.
    fn go_to_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.needs_repository("find its files", cx) {
            return;
        }
        let Some(worktree) = self.selected.clone() else {
            return;
        };
        let changed = self
            .worktree(&worktree)
            .and_then(|w| w.files.as_ref())
            .map(|files| files.keys().cloned().collect())
            .unwrap_or_default();
        let Some(session) = self.sessions.get(&worktree) else {
            return;
        };
        let files = session.search_files.clone();
        let search = cx.new(|cx| FileSearch::new(files, changed, window, cx));
        let id = self.open_modal(Modal::GoToFile {
            worktree: worktree.clone(),
            search: search.clone(),
        });
        let open_in = worktree.clone();
        cx.subscribe_in(&search, window, move |this, _, event, window, cx| {
            if this.modal_for(id).is_none() {
                return;
            }
            this.close_modal(window, cx);
            if let FileSearchEvent::Open(file) = event
                && this.selected.as_deref() == Some(&open_in)
            {
                // From a list that may be older than the disk.
                if std::fs::symlink_metadata(open_in.join(file)).is_err() {
                    this.show_error(format!(
                        "{} isn't there anymore.",
                        crate::paths::display(file)
                    ));
                    cx.notify();
                    return;
                }
                this.open_file(&open_in, file, window, cx);
            }
        })
        .detach();
        window.focus(&search.read(cx).focus_handle(cx), cx);
        self.read_file_list(&worktree, cx);
        cx.notify();
    }

    fn picker_for(&self, path: &Path) -> Option<Entity<FileSearch>> {
        match &self.modal {
            Some(Modal::GoToFile { worktree, search }) if worktree == path => Some(search.clone()),
            _ => None,
        }
    }

    fn invalidate_file_list(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get_mut(path) {
            session.search_stale = true;
        }
        if self.picker_for(path).is_some() {
            self.read_file_list(path, cx);
        }
    }

    fn read_file_list(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(path) else {
            return;
        };
        if session.search_reading.is_some()
            || (!session.search_stale && session.search_files.is_some())
        {
            return;
        }
        self.next_search_read += 1;
        let read = self.next_search_read;
        session.search_reading = Some(read);
        session.search_stale = false;
        let worktree = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let task_worktree = worktree.clone();
            let result = cx
                .background_spawn(async move {
                    git::files(&task_worktree).map(FileList::new).map(Arc::new)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&worktree) else {
                    return;
                };
                if session.search_reading != Some(read) {
                    return;
                }
                session.search_reading = None;
                // Files changed while it was read: still newer than the
                // list before it, so it's used, then read again.
                let again = session.search_stale;
                match &result {
                    Ok(files) => session.search_files = Some(files.clone()),
                    Err(_) => session.search_stale = true,
                }
                if let Some(search) = this.picker_for(&worktree) {
                    search.update(cx, |search, cx| match result {
                        Ok(files) => search.set_files(files, cx),
                        Err(error) => search.set_error(format!("{error:#}").into(), cx),
                    });
                    if again {
                        this.read_file_list(&worktree, cx);
                    }
                }
            });
        })
        .detach();
    }

    fn open_settings(&mut self, project: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new("File or folder, such as .cache", cx));
        let base = branch_select(window, cx);
        let root = project.clone();
        cx.subscribe_in(
            &base,
            window,
            move |this, _, SelectEvent::Confirm(picked): &SelectEvent<_>, _, cx| {
                this.save_base_branch(&root, picked.as_deref(), cx)
            },
        )
        .detach();
        let chosen = self
            .config
            .project(&project)
            .and_then(|p| p.base_branch.clone());
        self.fill_branch_select(
            base.clone(),
            project.clone(),
            chosen,
            |_, _, _, _| {},
            window,
            cx,
        );
        cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Submit => this.add_shared_file(cx),
            TextInputEvent::Cancel => this.close_modal(window, cx),
            TextInputEvent::Changed => {
                if let Some(Modal::Settings { error, .. }) = &mut this.modal {
                    *error = None;
                }
                cx.notify();
            }
        })
        .detach();
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let include = worktree_include::patterns(&project).map_err(|e| format!("{e:#}").into());
        self.open_modal(Modal::Settings {
            project,
            input,
            base,
            focus,
            include,
            error: None,
            note: None,
            unlink: None,
            scroll: gpui::ScrollHandle::new(),
        });
        cx.notify();
    }

    fn add_shared_file(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::Settings {
            project,
            input,
            error,
            note,
            ..
        }) = &mut self.modal
        else {
            return;
        };
        let path = match shared_files::normalize(input.read(cx).text()) {
            Ok(path) => path,
            Err(e) => {
                *error = Some(format!("{e:#}").into());
                cx.notify();
                return;
            }
        };
        let project = project.clone();
        let Some(config) = self.config.project_mut(&project) else {
            return;
        };
        if config.shared_files.iter().any(|f| f.path == path) {
            *error = Some(format!("{path} is already linked.").into());
            cx.notify();
            return;
        }
        if !project.join(&path).exists() {
            *note = Some(
                format!("{path} isn't in the main worktree yet. It will be linked once it is.")
                    .into(),
            );
        } else {
            *note = None;
        }
        config.shared_files.push(SharedFile {
            path,
            ..SharedFile::default()
        });
        input.update(cx, |input, cx| input.set_text("", cx));
        self.save_config(cx);
        cx.notify();
    }

    /// Stops linking a file. Worktrees that already have a link to it keep
    /// it until the user accepts the offer to remove those links.
    fn remove_shared_file(&mut self, project: &Path, path: &str, cx: &mut Context<Self>) {
        let mut was_linked = false;
        if let Some(config) = self.config.project_mut(project) {
            was_linked = config
                .shared_files
                .iter()
                .any(|f| f.path == path && f.mode == ShareMode::Link);
            config.shared_files.retain(|f| f.path != path);
        }
        self.save_config(cx);
        cx.notify();
        if !was_linked {
            return;
        }
        let worktrees = self.linkable_worktrees(project);
        let (root, path) = (project.to_path_buf(), path.to_string());
        let id = self.modal_id;
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let links = cx
                .background_spawn(
                    async move { shared_files::links_to(&root, &worktrees, &task_path) },
                )
                .await;
            if links.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(Modal::Settings { unlink, .. }) = this.modal_for(id) {
                    *unlink = Some((path, links));
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn remove_links(&mut self, project: &Path, cx: &mut Context<Self>) {
        let Some(Modal::Settings { unlink, .. }) = &mut self.modal else {
            return;
        };
        let Some((path, links)) = unlink.take() else {
            return;
        };
        let root = project.to_path_buf();
        let id = self.modal_id;
        cx.spawn(async move |this, cx| {
            let results = cx
                .background_spawn({
                    let path = path.clone();
                    async move { shared_files::remove_links(&root, &path, &links) }
                })
                .await;
            let removed = results.iter().filter(|(_, r)| r.is_ok()).count();
            let errors: Vec<String> = results
                .into_iter()
                .filter_map(|(_, r)| r.err().map(|e| format!("{e:#}")))
                .collect();
            let _ = this.update(cx, |this, cx| {
                if let Some(Modal::Settings { note, .. }) = this.modal_for(id) {
                    let mut text = format!("Removed {} to {path}.", plural(removed, "link"));
                    for error in errors {
                        text.push(' ');
                        text.push_str(&error);
                        text.push('.');
                    }
                    *note = Some(text.into());
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// The worktrees shared files go into: all but the main one, and none
    /// whose folder is gone.
    fn linkable_worktrees(&self, project: &Path) -> Vec<PathBuf> {
        self.project(project)
            .map(|p| {
                p.worktrees
                    .iter()
                    .filter(|w| !w.entry.is_main && w.is_live())
                    .map(|w| w.entry.path.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Gives worktrees made before the settings their links and copies.
    fn apply_shared_files_everywhere(&mut self, project: &Path, cx: &mut Context<Self>) {
        let worktrees = self.linkable_worktrees(project);
        let root = project.to_path_buf();
        let config_path = self.config_path.clone();
        let config_ready = self.config_ready();
        let id = self.modal_id;
        cx.spawn(async move |this, cx| {
            let count = worktrees.len();
            let saved = config_ready.await;
            let problems = cx
                .background_spawn(async move { populate(&root, &worktrees, &config_path, saved) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(Modal::Settings { note, .. }) = this.modal_for(id) {
                    *note = Some(match problems {
                        None => format!("Updated {}.", plural(count, "worktree")).into(),
                        Some(problems) => problems.into(),
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the project's `.worktreeinclude` in its main worktree, making
    /// it first if there's none.
    fn edit_worktree_include(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let path = root.join(worktree_include::FILE);
        let made = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .and_then(|mut file| {
                std::io::Write::write_all(&mut file, worktree_include::STARTER.as_bytes())
            });
        if let Err(error) = made
            && error.kind() != std::io::ErrorKind::AlreadyExists
        {
            if let Some(Modal::Settings { error: shown, .. }) = &mut self.modal {
                *shown = Some(format!("Couldn't make {}: {error}", worktree_include::FILE).into());
            }
            cx.notify();
            return;
        }
        self.close_modal(window, cx);
        self.select(root.to_path_buf(), window, cx);
        self.open_file(root, Path::new(worktree_include::FILE), window, cx);
    }

    /// Saves the branch picked as the project's base, or `None` to have it
    /// detected again. By its full ref: `origin/dev` could also be a local
    /// branch of that name, and `dev` a tag.
    fn save_base_branch(&mut self, project: &Path, picked: Option<&str>, cx: &mut Context<Self>) {
        if let Some(config) = self.config.project_mut(project) {
            config.base_branch = picked.map(String::from);
        }
        self.save_config(cx);
        self.refresh_project(project, cx);
        cx.notify();
    }

    /// Use Detected, in the project settings: nothing is picked any more.
    pub(super) fn detect_base_branch(
        &mut self,
        project: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.save_base_branch(project, None, cx);
        if let Some(Modal::Settings { base, .. }) = &self.modal {
            base.clone()
                .update(cx, |base, cx| base.set_selected_index(None, window, cx));
        }
    }

    /// Shows a dialog; its id is what its tasks check before changing it.
    fn open_modal(&mut self, modal: Modal) -> u64 {
        self.modal_id += 1;
        self.modal = Some(modal);
        self.modal_id
    }

    /// The dialog that `id` was given to, if it's still open.
    fn modal_for(&mut self, id: u64) -> Option<&mut Modal> {
        self.modal.as_mut().filter(|_| self.modal_id == id)
    }

    fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = None;
        window.focus(&self.fallback_focus(cx), cx);
        cx.notify();
    }

    /// Where the keyboard goes when what had it is gone: the shown tab, or
    /// else the workspace itself, which takes the shortcuts. Never a tab
    /// behind an open dialog, which would get what's typed into it.
    fn fallback_focus(&self, cx: &App) -> FocusHandle {
        self.selected
            .as_ref()
            .filter(|_| self.modal.is_none())
            .and_then(|s| self.sessions.get(s))
            .and_then(Session::active_item)
            .and_then(|item| item.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone())
    }

    /// The terminals on screen: those shown in the selected worktree.
    fn shown_terminals(&self) -> Vec<Entity<TerminalView>> {
        let session = self.selected.as_ref().and_then(|s| self.sessions.get(s));
        session
            .into_iter()
            .flat_map(Session::shown_items)
            .filter_map(|item| match item {
                Item::Terminal { view, .. } => Some(view.clone()),
                _ => None,
            })
            .collect()
    }

    /// Whether the keyboard is in the right sidebar's panel: the file
    /// tree, the search field or the commit message.
    fn panel_has_focus(&self, window: &Window, cx: &App) -> bool {
        let Some(session) = self.selected.as_ref().and_then(|s| self.sessions.get(s)) else {
            return false;
        };
        let tree = session
            .tree
            .as_ref()
            .map(|(t, _)| t.read(cx).focus_handle(cx));
        let find = session
            .find
            .as_ref()
            .map(|(f, _)| f.read(cx).focus_handle(cx));
        let commit = session
            .commit_box
            .as_ref()
            .map(|(c, _)| c.read(cx).focus_handle(cx));
        [tree, find, commit]
            .into_iter()
            .flatten()
            .any(|handle| handle.contains_focused(window, cx))
    }

    // ---------- Helpers ----------

    fn project(&self, root: &Path) -> Option<&Project> {
        self.projects.iter().find(|p| p.root == root)
    }

    /// The branch `worktree`'s changes are compared with: the one it was
    /// made from, else the project's base. A project's root, which may not
    /// be a worktree Git lists, gets the project's base.
    fn base_of(&self, worktree: &Path) -> Option<String> {
        if let Some(found) = self.worktree(worktree) {
            return found.base.base.clone();
        }
        self.project_of(worktree)
            .and_then(|root| self.project(root))
            .and_then(Project::base)
            .cloned()
    }

    /// Why `worktree` isn't compared with the branch it was made from.
    fn base_note(&self, worktree: &Path) -> Option<&str> {
        self.worktree(worktree).and_then(|w| w.base.note.as_deref())
    }

    fn project_of(&self, worktree: &Path) -> Option<&Path> {
        self.projects
            .iter()
            .find(|p| {
                p.root == worktree
                    || p.worktrees.iter().any(|w| w.entry.path == worktree)
                    || p.repo()
                        .is_some_and(|repo| repo.made.iter().any(|made| made == worktree))
            })
            .map(|p| p.root.as_path())
    }

    fn worktree(&self, path: &Path) -> Option<&Worktree> {
        self.projects
            .iter()
            .flat_map(|p| &p.worktrees)
            .find(|w| w.entry.path == path)
    }

    fn worktree_label(&self, path: &Path) -> String {
        match self.worktree(path) {
            // A folder has no branch: it goes by its name.
            Some(worktree) if !self.is_folder(path) => worktree.entry.label(),
            _ => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| crate::paths::display(path)),
        }
    }

    /// "project / worktree", to say which one a message is about.
    fn worktree_title(&self, path: &Path) -> String {
        let label = self.worktree_label(path);
        match self.project_of(path).and_then(|root| self.project(root)) {
            Some(project) if !project.is_folder() => format!("{} / {label}", project.name),
            _ => label,
        }
    }

    fn show_error(&mut self, text: impl Into<SharedString>) {
        let text = text.into();
        log::warn!("{text}");
        self.notice = Some(Notice {
            text,
            is_error: true,
            command: None,
        });
    }

    /// Everything the status dots show, worktrees' and tabs', as one number
    /// that changes when any of them does.
    fn activity(&self, cx: &App) -> u64 {
        use std::hash::{Hash as _, Hasher as _};
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        let mut paths: Vec<&PathBuf> = self.sessions.keys().collect();
        paths.sort();
        for path in paths {
            path.hash(&mut hasher);
            self.dot(path, cx).hash(&mut hasher);
            for terminal in self.sessions[path].terminals() {
                terminal.read(cx).is_active().hash(&mut hasher);
            }
        }
        hasher.finish()
    }

    fn dot(&self, path: &Path, cx: &App) -> Dot {
        let Some(session) = self.sessions.get(path) else {
            return Dot::None;
        };
        if session.terminals().next().is_none() {
            return Dot::None;
        }
        let terminals = session.terminals().map(|t| t.read(cx));
        let mut working = false;
        let mut unseen = false;
        for terminal in terminals {
            working |= terminal.is_active();
            unseen |= terminal
                .last_output()
                .is_some_and(|at| at > session.seen_at + terminal::ACTIVE_FOR);
        }
        let looking = self.selected.as_deref() == Some(path);
        if working {
            Dot::Working
        } else if !looking && (session.bell || unseen) {
            Dot::NeedsYou
        } else {
            Dot::Idle
        }
    }
}

impl Project {
    fn new(root: PathBuf, expanded: bool, owner: Option<String>) -> Self {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::paths::display(&root));
        let origin = Origin {
            owner,
            config_changed: None,
        };
        Self {
            kind: ProjectKind::Repo(Repo {
                origin,
                ..Repo::default()
            }),
            root,
            name: name.into(),
            expanded,
            worktrees: Vec::new(),
            error: None,
            loaded: false,
        }
    }

    fn is_folder(&self) -> bool {
        matches!(self.kind, ProjectKind::Folder { .. })
    }

    fn repo(&self) -> Option<&Repo> {
        match &self.kind {
            ProjectKind::Folder { .. } => None,
            ProjectKind::Repo(repo) => Some(repo),
        }
    }

    fn repo_mut(&mut self) -> Option<&mut Repo> {
        match &mut self.kind {
            ProjectKind::Folder { .. } => None,
            ProjectKind::Repo(repo) => Some(repo),
        }
    }

    /// The branch its worktrees are compared with, unless they were made
    /// from another.
    fn base(&self) -> Option<&String> {
        self.repo()?.base.as_ref()
    }

    /// The GitHub user or organisation it's listed under.
    fn owner(&self) -> Option<&str> {
        match &self.kind {
            ProjectKind::Folder { owner } => owner.as_deref(),
            ProjectKind::Repo(repo) => repo.origin.owner.as_deref(),
        }
    }
}

/// A project's branches and the names of its remotes.
struct Refs {
    branches: Vec<git::Branch>,
    remotes: Vec<String>,
}

static NO_REFS: Refs = Refs {
    branches: Vec::new(),
    remotes: Vec::new(),
};

/// A project as just read, or why it couldn't be: as the kind it was when the
/// read began, which may have changed since.
enum ProjectState {
    /// Whether the folder is there.
    Folder(anyhow::Result<()>),
    Repo(anyhow::Result<RepoState>),
}

struct RepoState {
    base: Option<String>,
    git_dir: Option<PathBuf>,
    origin: Origin,
    worktrees: Vec<WorktreeEntry>,
    bases: HashMap<PathBuf, git::WorktreeBase>,
}

/// A project's worktrees, its base branch, and the branch each worktree is
/// compared with: a few quick Git commands.
fn load_project(
    root: &Path,
    base_override: Option<String>,
    origin: Origin,
    reflogs: &mut git::Reflogs,
) -> anyhow::Result<RepoState> {
    if !root.exists() {
        anyhow::bail!("{} no longer exists", crate::paths::display(root));
    }
    let git_dir = git::common_dir(root).ok();
    let is_ours = |entry: &WorktreeEntry| {
        let git_dir = git_dir.as_deref();
        entry.is_main || git_dir.is_none_or(|dir| !git::is_anothers(&entry.path, dir))
    };
    let worktrees: Vec<WorktreeEntry> = git::list_worktrees(root)?
        .into_iter()
        .filter(|entry| !entry.is_bare && is_ours(entry))
        .collect();
    let base = base_override.or_else(|| git::detect_base(root));
    let bases = git::worktree_bases(
        root,
        &worktrees,
        base.as_deref(),
        git_dir.as_deref(),
        reflogs,
    );
    let origin = origin.read(root, git_dir.as_deref());
    Ok(RepoState {
        base,
        git_dir,
        origin,
        worktrees,
        bases,
    })
}

struct WorktreeState {
    /// `None` when nothing that changed matters to Git.
    files: Option<anyhow::Result<BTreeMap<PathBuf, FileStatus>>>,
    use_diff: bool,
    /// Folders found to be ignored, to skip from now on.
    ignored_dirs: Vec<PathBuf>,
}

/// A worktree's changed files. When it runs because `changed` files were
/// written, it first asks Git whether any of them matter: a build writing
/// thousands of files into an ignored `target/` costs one `check-ignore`.
fn load_worktree(
    path: &Path,
    base: Option<String>,
    changed: Option<Vec<PathBuf>>,
    use_diff: bool,
) -> WorktreeState {
    let mut ignored_dirs = Vec::new();
    if let Some(changed) = changed {
        let folders: BTreeSet<PathBuf> = changed
            .iter()
            .flat_map(|p| watch::ancestors(p).map(Path::to_path_buf))
            .collect();
        let ask: Vec<PathBuf> = folders.iter().chain(&changed).cloned().collect();
        // If Git can't say, assume the change matters.
        if let Ok(ignored) = git::ignored(path, &ask) {
            ignored_dirs = folders
                .iter()
                .filter(|f| ignored.contains(*f))
                .cloned()
                .collect();
            let matters = changed.iter().any(|p| !watch::is_ignored(&ignored, p));
            if !matters {
                return WorktreeState {
                    files: None,
                    use_diff: false,
                    ignored_dirs,
                };
            }
        }
    }
    WorktreeState {
        files: (!use_diff).then(|| git::changed_files(path, base.as_deref())),
        use_diff,
        ignored_dirs,
    }
}

/// The row a sidebar's title sits in, the same height on both sides.
fn sidebar_heading() -> gpui::Div {
    div()
        .h(px(48.))
        .flex_none()
        .flex()
        .items_center()
        .justify_between()
        .px_4()
        .pt_2()
}

/// A line of text where a sidebar's content would be.
fn sidebar_hint(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .px_4()
        .py_3()
        .text_color(theme::faint())
        .child(text.into())
}

/// How far apart the line between a branch's own commits and its base's keeps
/// them, half of it on each side.
const BASE_LINE_GAP: f32 = 8.;

/// The line between a branch's own commits and the ones its base has, in the
/// middle of the gap above the first of those.
fn base_line(base: SharedString) -> impl IntoElement {
    const HEIGHT: f32 = 12.;
    div()
        .absolute()
        .top(px((BASE_LINE_GAP - HEIGHT) / 2.))
        .left_0()
        .w_full()
        .h(px(HEIGHT))
        .px_4()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .absolute()
                .top(px(HEIGHT / 2.))
                .left_0()
                .w_full()
                .h(px(1.))
                .bg(theme::border()),
        )
        .child(
            div()
                .relative()
                .max_w(gpui::relative(0.7))
                .px_1()
                .bg(theme::sidebar_bg())
                .text_size(px(10.))
                .line_height(px(HEIGHT))
                .text_color(theme::faint())
                .truncate()
                .child(base),
        )
}

/// The strip along a sidebar's inner edge that resizes it when dragged.
fn edge_handle(edge: Edge) -> impl IntoElement {
    let handle = div()
        .id(match edge {
            Edge::Left => "resize-left",
            Edge::Right => "resize-right",
        })
        .absolute()
        .top_0()
        .bottom_0()
        .w(px(6.))
        .cursor(CursorStyle::ResizeLeftRight)
        .on_drag(DraggedEdge(edge), |_, _, _, cx| cx.new(|_| NoPreview));
    match edge {
        Edge::Left => handle.right(px(-3.)),
        Edge::Right => handle.left(px(-3.)),
    }
}

/// How wide a sidebar dragged to `wanted` gets: within its limits, and
/// leaving the centre its room next to the other sidebar, if that's open.
fn sidebar_width(wanted: f32, viewport: f32, other: Option<f32>, centre: f32) -> f32 {
    let room = viewport - other.unwrap_or(0.) - centre;
    let max = room.clamp(Sidebar::MIN_WIDTH, Sidebar::MAX_WIDTH);
    wanted.clamp(Sidebar::MIN_WIDTH, max).round()
}

/// How wide the two sidebars are drawn: as wide as they were dragged, or in
/// a window too narrow for that, narrowed until the centre has its room,
/// each by its share of what it has above the least it can be. The widths
/// they were given are kept, for when the window is wide again.
fn shown_widths(left: Sidebar, right: Sidebar, viewport: f32, centre: f32) -> (f32, f32) {
    let spare = |sidebar: Sidebar| {
        if sidebar.open {
            (sidebar.width - Sidebar::MIN_WIDTH).max(0.)
        } else {
            0.
        }
    };
    let taken = |sidebar: Sidebar| if sidebar.open { sidebar.width } else { 0. };
    let over = taken(left) + taken(right) + centre - viewport;
    let both = spare(left) + spare(right);
    if over <= 0. || both <= 0. {
        return (left.width, right.width);
    }
    let share = (over / both).min(1.);
    let width = |sidebar: Sidebar| (sidebar.width - spare(sidebar) * share).floor();
    (width(left), width(right))
}

struct DiffRows {
    rows: Vec<Row>,
    /// The row where each file starts.
    file_rows: Vec<usize>,
}

/// Puts newly read files in a review, keeping the reader's place. Returns
/// whether they still need colouring.
fn take_files(
    diff: &mut DiffState,
    files: Vec<FileDiff>,
    staged: usize,
    rows: DiffRows,
    colors: Option<diff::DiffColors>,
) -> bool {
    // Kept on the line being read, wherever it moved, or where it was
    // when it was put away.
    let anchor = scroll_anchor(diff).or(diff.parked.take());
    diff.load = Load::Done;
    diff.files = Arc::new(files);
    diff.staged = staged;
    diff.rows = Rc::new(rows.rows);
    diff.file_rows = rows.file_rows;
    diff.scroll.reset(diff.rows.len());
    diff.generation += 1;
    let colour_later = colors.is_none();
    diff.colors = Arc::new(colors.unwrap_or_default());
    if let Some(anchor) = anchor {
        restore_anchor(diff, anchor);
    }
    colour_later
}

/// The diff's rows. With `staged`, the Changes tab's: a heading before
/// the staged files and one before the rest.
fn build_rows(files: &[FileDiff], staged: Option<usize>) -> DiffRows {
    let mut rows = Vec::new();
    let mut file_rows = Vec::new();
    for (f, file) in files.iter().enumerate() {
        match staged {
            Some(staged) if f == 0 && staged > 0 => {
                rows.push(Row::Section(scm::Section::Staged, f))
            }
            Some(staged) if f == staged => rows.push(Row::Section(scm::Section::Unstaged, f)),
            _ => {}
        }
        file_rows.push(rows.len());
        rows.push(Row::File(f));
        if file.binary
            || file.unread.is_some()
            || file.collapsed
            || matches!(file.status, FileStatus::Staged | FileStatus::StagedRemoval)
        {
            rows.push(Row::Note(f));
        }
        for (h, hunk) in file.hunks.iter().enumerate() {
            rows.push(Row::Hunk(f, h));
            rows.extend((0..hunk.lines.len()).map(|l| Row::Line(f, h, l)));
        }
        if file.hidden_lines > 0 {
            rows.push(Row::Hidden(f));
        }
    }
    DiffRows { rows, file_rows }
}

/// How tall a line of the diff is. A long one wraps onto more of them.
const DIFF_LINE_HEIGHT: gpui::Pixels = px(20.);

/// How tall a file's header in the diff is: two lines, to stand out.
const HEADER_HEIGHT: gpui::Pixels = px(40.);

/// Which files' headers to draw over the diff, and how far down it each
/// goes, with `first` the row at the top, `height` in view, and `row_top`
/// how far down a row from there on is, if it's been measured. A header is
/// at its file's first row, until that scrolls off; then it stays at the top
/// while the file is there, so what's being read is always named, and the
/// next file (or the heading before it) pushes it out.
fn header_places(
    rows: &[Row],
    file_rows: &[usize],
    first: usize,
    height: gpui::Pixels,
    row_top: impl Fn(usize) -> Option<gpui::Pixels>,
) -> Vec<(usize, gpui::Pixels)> {
    let Some(first_file) = rows.get(first).map(row_file) else {
        return Vec::new();
    };
    file_rows
        .iter()
        .enumerate()
        .skip(first_file)
        .map_while(|(f, &start)| {
            let top = if start < first {
                px(0.)
            } else {
                row_top(start).filter(|&top| top < height)?.max(px(0.))
            };
            let end = match file_rows.get(f + 1) {
                Some(&next) if matches!(rows[next - 1], Row::Section(..)) => next - 1,
                Some(&next) => next,
                // Nothing after the last file pushes its header out.
                None => return Some((f, top)),
            };
            // An end not measured yet is well below what's in view.
            let lowest = row_top(end).map(|end| end - HEADER_HEIGHT);
            Some((f, lowest.map_or(top, |lowest| top.min(lowest))))
        })
        .collect()
}

/// `1.2 MB`, for files too big to show and folders to clean up.
fn file_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        1_000_000..1_000_000_000 => format!("{:.1} MB", bytes as f64 / 1e6),
        _ => format!("{:.1} GB", bytes as f64 / 1e9),
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// Said when what kept a deleted worktree's commits went just then.
fn commits_kept(worktree: &str, name: &str) -> String {
    format!(
        "{worktree} is deleted, but what kept its commits has just changed, so they're kept \
         as {name}."
    )
}

/// What deleting a worktree with commits on no branch loses.
fn lost_loose(loose: &git::LooseCommits) -> String {
    match loose.count {
        Some(1) => "1 commit here is on no branch, and will be lost.".into(),
        Some(n) => format!("{n} commits here are on no branch, and will be lost."),
        None => "Couldn't check whether the commits here are on a branch. Any that aren't will \
                 be lost."
            .into(),
    }
}

/// What deleting a branch loses, or `None` when that's nothing: its commits
/// are on another branch, or its changes are in its base.
fn lost_commits(branch: &git::BranchTip) -> Option<String> {
    if branch.in_base.is_some() {
        return None;
    }
    match branch.only_here {
        Some(0) => None,
        Some(1) => Some("1 commit is on no other branch, and would be lost.".into()),
        Some(n) => Some(format!(
            "{n} commits are on no other branch, and would be lost."
        )),
        None => Some(
            "Couldn't check whether its commits are on another branch. Any that aren't would \
             be lost."
                .into(),
        ),
    }
}

/// Why a locked worktree isn't deleted, with the reason it was locked.
fn locked_message(label: &str, reason: &str) -> String {
    let why = if reason.is_empty() {
        String::new()
    } else {
        format!(" (\u{201c}{reason}\u{201d})")
    };
    format!(
        "Couldn't delete {label}: it's locked{why}, so Git won't remove it. \
         Unlock it with `git worktree unlock` if nothing needs it, then delete it again."
    )
}

/// What Git would refuse to delete a worktree for, or would delete with
/// it, found before anything stops.
#[derive(Debug, Default)]
struct RemovalCheck {
    /// Locked, with its reason (empty for none): Git refuses it.
    locked: Option<String>,
    /// Submodules, or what's left of them: Git refuses without `--force`.
    submodules: bool,
    /// Changes or untracked files: Git refuses without `--force`.
    uncommitted: bool,
    /// Ignored files only in this worktree, to name in the prompt.
    ignored: Vec<String>,
    /// Those couldn't be listed, so there may be some. The prompt says all
    /// files go, but Clean Up mustn't call it safe.
    ignored_unknown: bool,
    /// With a detached HEAD, its commits: Git deletes those that are on no
    /// branch without a word.
    loose: Option<git::LooseCommits>,
    /// What couldn't be found out, in Git's words. Asked about as if it
    /// had changes, never taken to mean there are none.
    unknown: Option<String>,
}

impl RemovalCheck {
    fn read(main: &Path, worktree: &Path) -> Self {
        let mut check = Self::default();
        let mut unknown = Vec::new();
        if let Err(error) = check.read_entry(main, worktree) {
            unknown.push(format!("{error:#}"));
        }
        // Its folder was deleted by hand: there are no files to lose or
        // to ask Git about, and Git drops its record without `--force`.
        let folder = std::fs::symlink_metadata(worktree);
        if matches!(folder, Err(error) if error.kind() == std::io::ErrorKind::NotFound) {
            check.unknown = unknown.pop();
            return check;
        }
        match git::has_submodules(worktree) {
            Ok(submodules) => check.submodules = submodules,
            Err(error) => unknown.push(format!("{error:#}")),
        }
        match git::has_uncommitted(worktree) {
            Ok(uncommitted) => check.uncommitted = uncommitted,
            Err(error) => unknown.push(format!("{error:#}")),
        }
        match git::ignored_only_here(main, worktree) {
            Ok(ignored) => check.ignored = ignored,
            // Only named in the prompt; it still says the files go.
            Err(error) => {
                check.ignored_unknown = true;
                log::warn!(
                    "couldn't list the ignored files in {}: {error:#}",
                    crate::paths::display(worktree)
                );
            }
        }
        check.unknown = (!unknown.is_empty()).then(|| unknown.join("; "));
        check
    }

    /// The part that the repository knows, folder or not.
    fn read_entry(&mut self, main: &Path, worktree: &Path) -> anyhow::Result<()> {
        if let Some(entry) = git::worktree_entry(main, worktree)? {
            self.loose = git::loose_commits(main, &entry);
            self.locked = entry.locked;
        }
        Ok(())
    }

    /// What Git refused to delete a worktree for, if `--force` gets past
    /// it: something that turned up after the last check, or that the
    /// checks don't know to look for.
    fn refused(error: &anyhow::Error) -> Option<Self> {
        let text = format!("{error:#}");
        let check = Self {
            submodules: text.contains("containing submodules"),
            uncommitted: text.contains("modified or untracked files")
                || text.contains("use --force"),
            ..Self::default()
        };
        (check.submodules || check.uncommitted).then_some(check)
    }

    /// What to say of the commits that are lost, if any are.
    fn lost_loose(&self) -> Option<String> {
        let loose = self.loose.as_ref();
        loose.filter(|loose| loose.count != Some(0)).map(lost_loose)
    }

    /// Whether Git would refuse without `--force`, or might.
    fn forces(&self) -> bool {
        self.uncommitted || self.submodules || self.unknown.is_some()
    }

    /// Whether this found something to lose that `agreed` doesn't have.
    fn beyond(&self, agreed: &Self) -> bool {
        (self.uncommitted && !agreed.uncommitted)
            || (self.submodules && !agreed.submodules)
            || (self.unknown.is_some() && agreed.unknown.is_none())
            || self.loose.as_ref().is_some_and(|loose| {
                loose.count != Some(0) &&
                // At another commit they aren't the ones agreed to, and there
                // are more once a branch that had some is gone.
                agreed.loose.as_ref().is_none_or(|known| {
                    let count = |found: &git::LooseCommits| found.count.unwrap_or(u32::MAX);
                    known.head != loose.head || count(loose) > count(known)
                })
            })
    }

    /// Takes what `other` found as agreed to as well.
    fn add(&mut self, other: Self) {
        self.uncommitted |= other.uncommitted;
        self.submodules |= other.submodules;
        self.unknown = self.unknown.take().or(other.unknown);
        self.loose = other.loose.or(self.loose.take());
    }

    /// The question to ask before `--force`, if Git would refuse without
    /// it, or might, or before losing commits, which it wouldn't mention. It
    /// names everything found: agreeing to one loss isn't agreeing to
    /// another.
    fn needs_force(&self, label: &str) -> Option<(String, String)> {
        const CHANGES: &str = "loses those changes for good";
        const SUBMODULES: &str = "deletes its copies of the submodules' repositories, with any \
                                  commits in them that aren't pushed";
        let loose = self.lost_loose();
        let also = loose.as_ref().map_or(String::new(), |l| format!(" {l}"));
        let (title, lost) = match (self.uncommitted, self.submodules, &self.unknown) {
            (true, true, _) => (
                format!("{label} has changes that aren't committed, and submodules"),
                format!("{CHANGES}, and {SUBMODULES}"),
            ),
            (true, false, _) => (
                format!("{label} has changes that aren't committed"),
                CHANGES.into(),
            ),
            (false, true, _) => (format!("{label} has submodules"), SUBMODULES.into()),
            (false, false, Some(error)) => {
                return Some((
                    format!("Couldn't check {label} for changes that aren't committed"),
                    format!("Git said: {error}. Deleting it anyway loses any for good.{also}"),
                ));
            }
            (false, false, None) => {
                return Some((format!("{label} has commits that are on no branch"), loose?));
            }
        };
        let more = self.unknown.as_ref().map_or(String::new(), |error| {
            format!(" There may be more to lose, as not everything could be checked: {error}.")
        });
        Some((title, format!("Deleting it anyway {lost}.{also}{more}")))
    }
}

/// The longest line drawn; past this it's cut short.
const MAX_DRAWN_CHARS: usize = 400;

/// How a tab is drawn in the diff.
const TAB: &str = "    ";

/// A diff line as drawn: tabs as four spaces, cut short if very long (or
/// already cut when it was read, `cut`), with `highlights` moved to match.
/// Only the part drawn is looked at, however long the line. Ranges that
/// don't fall on character boundaries are dropped rather than trusted.
fn display_line(
    text: &str,
    cut: bool,
    highlights: &[(Range<usize>, gpui::HighlightStyle)],
) -> (SharedString, Vec<(Range<usize>, gpui::HighlightStyle)>) {
    let end = text
        .char_indices()
        .nth(MAX_DRAWN_CHARS)
        .map_or(text.len(), |(ix, _)| ix);
    let drawn = &text[..end];
    let mut shown = String::with_capacity(drawn.len() + 8);
    // Where each byte of the drawn part lands in `shown`.
    let mut at = vec![usize::MAX; drawn.len() + 1];
    for (ix, c) in drawn.char_indices() {
        at[ix] = shown.len();
        if c == '\t' {
            shown.push_str(TAB);
        } else {
            shown.push(c);
        }
    }
    at[end] = shown.len();
    if end < text.len() || cut {
        shown.push('…');
    }
    let highlights = highlights
        .iter()
        .filter_map(|(range, style)| {
            let (start, stop) = (range.start.min(end), range.end.min(end));
            let (start, stop) = (*at.get(start)?, *at.get(stop)?);
            (start < stop && stop != usize::MAX).then_some((start..stop, *style))
        })
        .collect();
    (shown.into(), highlights)
}

/// Text in a fixed-height diff row, such as a hunk's header, drawn as its
/// lines are.
fn display_text(text: &str) -> SharedString {
    display_line(text, false, &[]).0
}

// ---------- Drawing ----------

fn field_label(text: &'static str) -> gpui::Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::muted())
        .child(text)
}

type BranchSelect = SelectState<SearchableVec<git::Branch>>;

/// A dropdown of branches that can be searched, empty until
/// [`Workspace::fill_branch_select`] lists them.
fn branch_select(window: &mut Window, cx: &mut Context<Workspace>) -> Entity<BranchSelect> {
    cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true))
}

/// How a [`branch_select`] is drawn; `placeholder` shows with none picked.
/// Not to be put in a scrolling box, which would cut its list off.
fn branch_dropdown(
    state: &Entity<BranchSelect>,
    placeholder: impl Into<SharedString>,
) -> Select<SearchableVec<git::Branch>> {
    Select::new(state)
        .placeholder(placeholder)
        .search_placeholder("Find a branch")
        .menu_max_h(px(260.))
}

/// What the branch picked under "Start from" is, since `dev` and
/// `origin/dev` look like two names for one thing and aren't: `dev` is the
/// branch on this Mac, and `origin/dev` is this Mac's copy of `dev` on
/// `origin`, as of the last fetch, which `git branch` doesn't even list.
fn start_hint(selected: Option<&git::Branch>, fetch: bool) -> Option<String> {
    let branch = selected?;
    let name = &branch.name;
    Some(match (&branch.upstream, fetch) {
        (Some((remote, there)), true) => format!(
            "{name} is this Mac's copy of {there} on {remote}. It's fetched first, so it's \
             the latest."
        ),
        (Some((remote, there)), false) => format!(
            "{name} is this Mac's copy of {there} on {remote}, from the last fetch, so it may \
             be behind {remote}."
        ),
        (None, true) => format!(
            "{name} is your local branch. Its remote branch is fetched first; if {name} is \
             behind, it starts from that instead."
        ),
        (None, false) => format!(
            "{name} is your local branch, as it is on this Mac: it may be behind the remote, \
             and has any commits you haven't pushed."
        ),
    })
}

/// A branch in the "Start from" dropdown, found by typing part of its name.
impl SearchableListItem for git::Branch {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &String {
        &self.full
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(Icon::GitBranch.sized(px(12.), theme::faint()))
            .child(div().flex_1().min_w_0().truncate().child(self.name.clone()))
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(theme::faint())
                    .child(if self.is_remote() {
                        "remote copy"
                    } else {
                        "local"
                    }),
            )
    }
}

fn button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    button_hovering(id, label, theme::text())
}

/// A button for something destructive: it turns red on hover. GPUI allows
/// one hover style per element, so this can't be added to `button` later.
fn danger_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    button_hovering(id, label, theme::red())
}

fn button_hovering(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
    hover_text: Hsla,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id.into())
        .flex_none()
        .px_2()
        .py_1()
        .rounded_md()
        .text_sm()
        .text_color(theme::muted())
        .cursor_pointer()
        .hover(move |s| s.bg(theme::hover()).text_color(hover_text))
        .child(label.into())
}

/// A button with an outline, for one that stands alone among text, where
/// [`button`] would look like more of it.
fn outlined_button(
    id: impl Into<gpui::ElementId>,
    label: impl Into<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    button(id, label).border_1().border_color(theme::border())
}

/// A dialog's middle, which scrolls when the window is short, so the title
/// and buttons stay. Its scrollbar is always there when there's more than
/// fits, as nothing else says so, and sits in the dialog's margin (`p_5`),
/// beside the content rather than over it.
fn scrolling<H: gpui_component::scroll::ScrollbarHandle + Clone>(
    handle: &H,
    content: impl Styled + IntoElement,
) -> gpui::Div {
    use gpui_component::scroll::{Scrollbar, ScrollbarMode};
    const MARGIN: gpui::Pixels = px(20.);
    div()
        .relative()
        .flex()
        .flex_col()
        .flex_shrink(1.)
        .min_h_0()
        .mr(-MARGIN)
        .child(content.min_h_0().pr(MARGIN))
        .child(
            div().absolute().inset_0().child(
                Scrollbar::vertical(handle)
                    .mode(ScrollbarMode::Always)
                    .styles(|styles| {
                        styles
                            .track(|style| style.bg(gpui::transparent_black()))
                            .thumb(|style| style.bg(theme::faint()))
                            .thumb_hover(|style| style.bg(theme::muted()))
                            .thumb_active(|style| style.bg(theme::muted()))
                    }),
            ),
        )
}

/// A box for paths and patterns, a line each, apart from the text around it.
fn code_box() -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .px_2()
        .py_1p5()
        .rounded_md()
        .bg(theme::terminal_bg())
        .font_family(theme::mono_font())
        .text_xs()
        .text_color(theme::text())
}

/// The first `shown` of `names` in a [`code_box`], then how many more.
fn names_box(names: &[String], shown: usize) -> gpui::Div {
    let more = names.len().saturating_sub(shown);
    code_box()
        .children(
            names
                .iter()
                .take(shown)
                .map(|name| div().truncate().child(name.clone())),
        )
        .when(more > 0, |el| {
            el.child(
                div()
                    .text_color(theme::faint())
                    .child(format!("and {more} more")),
            )
        })
}

/// A button with a Lucide icon, and a label if it has one.
fn icon_button(
    id: impl Into<gpui::ElementId>,
    icon: Icon,
    label: Option<SharedString>,
) -> gpui::Stateful<gpui::Div> {
    icon_button_tinted(id, icon, label, theme::muted())
}

/// An icon button whose icon and label rest at `color` and brighten on hover.
/// GPUI tints an icon with its own colour, so the icon follows the button's
/// hover through a group.
fn icon_button_tinted(
    id: impl Into<gpui::ElementId>,
    icon: Icon,
    label: Option<SharedString>,
    color: Hsla,
) -> gpui::Stateful<gpui::Div> {
    const GROUP: &str = "icon-button";
    let labelled = label.is_some();
    div()
        .id(id.into())
        .group(GROUP)
        .flex_none()
        .flex()
        .items_center()
        .gap_1p5()
        .when(labelled, |el| el.px_2().py_1())
        .when(!labelled, |el| el.p_1())
        .rounded_md()
        .text_sm()
        .text_color(color)
        .cursor_pointer()
        .hover(|s| s.bg(theme::hover()).text_color(theme::text()))
        .child(
            icon.view(color)
                .group_hover(GROUP, |s| s.text_color(theme::text())),
        )
        .children(label)
}

/// A dot in the corner of an icon button, for something it hides. The button
/// has to be `relative`.
fn corner_dot(color: Hsla) -> gpui::Div {
    div()
        .absolute()
        .top(px(1.))
        .right(px(1.))
        .size(px(6.))
        .rounded_full()
        .bg(color)
}

/// What the push button says beside its arrow, and on hover: how many
/// commits a push would send, and where.
fn push_label(unpushed: &scm::Unpushed, pushing: bool) -> (Option<SharedString>, SharedString) {
    let commits = |n: u32| match n {
        1 => "1 commit".to_string(),
        n => format!("{n} commits"),
    };
    if pushing {
        return (None, "Pushing…".into());
    }
    match unpushed {
        scm::Unpushed::Unknown => (None, "Push to origin".into()),
        scm::Unpushed::Tracking {
            upstream,
            ahead,
            behind,
        } => {
            let mut tip = match ahead {
                0 => format!("Nothing to push to {upstream}"),
                n => format!("Push {} to {upstream}", commits(*n)),
            };
            if *behind > 0 {
                tip.push_str(&format!(" · {} behind", commits(*behind)));
            }
            let count = (*ahead > 0).then(|| ahead.to_string().into());
            (count, tip.into())
        }
        scm::Unpushed::NotOnRemote { branch, commits: n } => {
            let tip = match n {
                0 => format!("Publish {branch} to origin"),
                n => format!(
                    "Publish {branch} to origin: {} not on origin yet",
                    commits(*n)
                ),
            };
            let count = match n {
                0 => "new".to_string(),
                n => format!("{n} new"),
            };
            (Some(count.into()), tip.into())
        }
    }
}

/// A tab's close icon, which brightens when its button is hovered.
fn close_icon() -> gpui::Svg {
    Icon::X
        .sized(px(12.), theme::faint())
        .group_hover("tab-close", |s| s.text_color(theme::text()))
}

/// A small filled circle, for an unsaved file.
fn unsaved_dot() -> gpui::Div {
    div()
        .size(px(8.))
        .flex_none()
        .rounded_full()
        .bg(theme::accent())
}

/// The icon for a worktree's changes, wherever they're shown.
const CHANGES_ICON: Icon = Icon::GitBranch;

/// What a worktree's status dot means, for its tooltip. `None` for the
/// states that show no dot in the sidebar.
/// The line under a worktree's name: "2 terminals · 5 changes", leaving out
/// what there's none of. None when there's nothing to say.
fn worktree_details(terminals: usize, changes: Option<usize>) -> Option<String> {
    let parts: Vec<String> = [
        (terminals > 0).then(|| plural(terminals, "terminal")),
        changes.filter(|&n| n > 0).map(|n| plural(n, "change")),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// That line, led by the status dot while a terminal is working or needs a
/// look.
fn row_details(id: impl Into<gpui::ElementId>, dot: Dot, details: String) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .text_xs()
        .text_color(theme::muted())
        .when_some(dot_meaning(dot), |el, meaning| {
            el.child(
                div()
                    .id(id)
                    .flex_none()
                    .size(px(6.))
                    .rounded_full()
                    .bg(dot_color(dot))
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(meaning).build(window, cx)
                    }),
            )
        })
        .child(div().min_w_0().truncate().child(details))
}

fn dot_meaning(dot: Dot) -> Option<&'static str> {
    match dot {
        Dot::None | Dot::Idle => None,
        Dot::Working => Some("Working: a terminal is printing output"),
        Dot::NeedsYou => Some("Needs a look: a terminal finished or rang while you were away"),
    }
}

fn dot_color(dot: Dot) -> gpui::Hsla {
    match dot {
        Dot::None => theme::faint(),
        Dot::Idle => theme::muted(),
        Dot::Working => theme::green(),
        Dot::NeedsYou => theme::yellow(),
    }
}

fn dot_element(dot: Dot) -> impl IntoElement {
    let color = dot_color(dot);
    let base = div().flex_none().size(px(8.)).rounded_full();
    if dot == Dot::None {
        base.border_1().border_color(color)
    } else {
        base.bg(color)
    }
}

/// Deletes a worktree, after asking: what a worktree's menu sends.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, gpui::Action)]
#[action(namespace = heatblast, no_json)]
pub struct DeleteWorktree {
    pub path: PathBuf,
}

/// Closes the tabs of a worktree Git no longer has, after asking.
#[derive(Clone, PartialEq, Eq, serde::Deserialize, gpui::Action)]
#[action(namespace = heatblast, no_json)]
pub struct CloseGoneWorktree {
    pub path: PathBuf,
}

/// Gives new `worktrees` of the project at `root` their links and the
/// copies `.worktreeinclude` names. Returns what went wrong, for the user.
/// Links wait for the settings to be saved (`settings_saved`); copies don't
/// need them.
fn populate(
    root: &Path,
    worktrees: &[PathBuf],
    config_path: &Path,
    settings_saved: bool,
) -> Option<String> {
    let mut notes = Vec::new();
    if !settings_saved {
        notes.push("Couldn't use the linked-file settings.".to_string());
    } else {
        match shared_files::apply_configured(root, worktrees, config_path) {
            Ok(found) => notes.extend(found),
            Err(error) => notes.push(format!("Couldn't add linked files. {error:#}")),
        }
    }
    // After the links, so a file both link and copy is linked.
    match worktree_include::copy_into(root, worktrees) {
        Ok(found) => notes.extend(found),
        Err(error) => notes.push(format!(
            "Couldn't copy the files {} names. {error:#}",
            worktree_include::FILE
        )),
    }
    (!notes.is_empty()).then(|| notes.join("\n"))
}

/// Where "open the folder" opens it, by its name on each platform.
const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Open in Finder"
} else if cfg!(windows) {
    "Show in Explorer"
} else {
    "Open Folder"
};

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport_height = window.viewport_size().height;
        self.end_tab_drag(window, cx);
        self.follow_keyboard(window, cx);
        let viewport_width = window.viewport_size().width / px(1.);
        let layout = self.config.layout;
        let (left_width, right_width) = shown_widths(
            layout.left,
            layout.right,
            viewport_width,
            self.centre_min_width(),
        );
        let taken = |sidebar: Sidebar, width: f32| if sidebar.open { width } else { 0. };
        let centre_width =
            viewport_width - taken(layout.left, left_width) - taken(layout.right, right_width);
        if let Some(session) = self
            .selected
            .as_ref()
            .and_then(|s| self.sessions.get_mut(s))
        {
            session.seen_at = Instant::now();
            session.bell = false;
        }
        if let Some(path) = self.selected.clone()
            && !self.is_folder(&path)
        {
            self.ensure_commit_box(&path, window, cx);
        }
        // Terminals off screen then redraw only when their status dot would
        // change, not for every line an agent prints.
        let shown = self.shown_terminals();
        for session in self.sessions.values() {
            for view in session.terminals() {
                let on_screen = shown.contains(view);
                view.update(cx, |view, _| view.set_on_screen(on_screen));
            }
        }

        div()
            .id("workspace")
            // Tab moves between the welcome's buttons. Anywhere else, it's for
            // what has the keyboard: a terminal, an editor, a dialog.
            .key_context(if self.selected.is_none() && self.modal.is_none() {
                "Workspace Welcome"
            } else {
                "Workspace"
            })
            .on_action(|_: &FocusNext, window, cx| window.focus_next(cx))
            .on_action(|_: &FocusPrev, window, cx| window.focus_prev(cx))
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .flex()
            .bg(theme::app_bg())
            .text_color(theme::text())
            .text_sm()
            // The terminal shows its links while Cmd is held, even with the
            // keyboard in the file tree.
            .on_modifiers_changed(cx.listener(
                |this, event: &gpui::ModifiersChangedEvent, window, cx| {
                    for view in this.shown_terminals() {
                        view.update(cx, |view, cx| {
                            view.modifiers_changed(&event.modifiers, window, cx)
                        });
                    }
                },
            ))
            .on_action(cx.listener(|this, _: &Quit, window, cx| this.request_quit(window, cx)))
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(cx.listener(|this, _: &ShowSettings, window, cx| {
                this.toggle_app_settings(window, cx)
            }))
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            // A dialog keeps the keyboard: Cmd-W, Cmd-T and the rest would act
            // on the tabs behind it, and type what follows into a terminal.
            .when(self.modal.is_none(), |el| {
                el.on_action(cx.listener(Self::add_project))
                    .on_action(cx.listener(|this, _: &NewWorktree, window, cx| {
                        if this.needs_repository("make another beside it", cx) {
                            return;
                        }
                        let project = this
                            .selected
                            .as_deref()
                            .and_then(|s| this.project_of(s))
                            .map(Path::to_path_buf)
                            .or_else(|| {
                                let groups = this.projects_by_owner();
                                let mut all = groups.iter().flat_map(|group| &group.projects);
                                let (_, first) = all.find(|(_, project)| !project.is_folder())?;
                                Some(first.root.clone())
                            });
                        if let Some(project) = project {
                            this.open_new_worktree(project, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                        if let Some(path) = this.selected.clone() {
                            this.open_terminal(&path, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                        this.close_active_tab(window, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &NextTab, window, cx| this.step_tab(1, window, cx)),
                    )
                    .on_action(cx.listener(|this, _: &PreviousTab, window, cx| {
                        this.step_tab(-1, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &MoveTabAcross, window, cx| {
                        this.send_tab_across(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &FocusLeftPane, window, cx| {
                        this.focus_pane(Side::Left, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &FocusRightPane, window, cx| {
                        this.focus_pane(Side::Right, window, cx)
                    }))
                    .on_action(cx.listener(|this, action: &ActivateTab, window, cx| {
                        let Some(path) = this.selected.clone() else {
                            return;
                        };
                        let len = this.sessions.get(&path).map_or(0, |s| s.items.len());
                        if len > 0 {
                            this.activate(&path, action.0.min(len - 1), window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &NextWorktree, window, cx| {
                        this.step_worktree(1, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &PreviousWorktree, window, cx| {
                        this.step_worktree(-1, window, cx)
                    }))
                    .on_action(cx.listener(|this, action: &DeleteWorktree, window, cx| {
                        this.remove_worktree(action.path.clone(), window, cx)
                    }))
                    .on_action(cx.listener(|this, action: &CloseGoneWorktree, window, cx| {
                        this.close_gone_worktree(action.path.clone(), window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ShowChanges, window, cx| {
                        if this.needs_repository("see its changes", cx) {
                            return;
                        }
                        this.show_panel(Panel::Changes, window, cx);
                        if let Some(path) = this.selected.clone() {
                            this.open_review(&path, Review::Local, None, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &ShowHistory, window, cx| {
                        if !this.needs_repository("see its history", cx) {
                            this.show_panel(Panel::History, window, cx)
                        }
                    }))
                    .on_action(
                        cx.listener(|this, _: &GoToFile, window, cx| this.go_to_file(window, cx)),
                    )
                    .on_action(cx.listener(|this, _: &FindInFiles, window, cx| {
                        this.find_in_files(window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ShowFiles, window, cx| {
                        this.show_panel(Panel::Files, window, cx);
                        let tree = this
                            .selected
                            .as_ref()
                            .and_then(|s| this.sessions.get(s))
                            .and_then(|s| s.tree.as_ref())
                            .map(|(tree, _)| tree.read(cx).focus_handle(cx));
                        if let Some(tree) = tree {
                            window.focus(&tree, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &Refresh, _, cx| {
                        // Asked for, so folders whose Git timed out are tried too.
                        git::retry_stalled();
                        // Each worktree's reload also loads its diff if it's on screen.
                        this.reload_all_trees(cx);
                        this.invalidate_history(None, cx);
                        this.refresh_all(cx);
                    }))
                    .on_action(cx.listener(|this, _: &ToggleLeftSidebar, window, cx| {
                        this.toggle_sidebar(Edge::Left, window, cx)
                    }))
                    .on_action(cx.listener(|this, _: &ToggleRightSidebar, window, cx| {
                        this.toggle_sidebar(Edge::Right, window, cx)
                    }))
            })
            .on_drag_move(cx.listener(Self::resize_sidebar))
            .on_drop(cx.listener(|this, _: &DraggedEdge, _, cx| this.save_config(cx)))
            .when(self.config.layout.left.open, |el| {
                el.child(self.render_sidebar(left_width, cx))
            })
            .child(self.render_main(centre_width, cx))
            .when(self.config.layout.right.open, |el| {
                el.child(self.render_right_sidebar(right_width, cx))
            })
            .when(self.modal.is_some(), |root| {
                root.child(self.render_modal(viewport_height, cx))
            })
    }
}

impl Workspace {
    fn render_sidebar(&self, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let only_starred = self.config.layout.starred;
        let mut list = div()
            .id("projects")
            .size_full()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .px_2()
            .pb_2();

        let entries = self.render_sidebar_entries(cx);
        let hint = if self.projects.is_empty() {
            // The middle of the window says how to add one.
            Some("No projects yet.")
        } else {
            (only_starred && entries.is_empty()).then(|| self.no_starred_hint())
        };
        if let Some(hint) = hint {
            list = list.child(div().px_2().py_3().text_color(theme::faint()).child(hint));
        }

        let list = div()
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_hidden()
            .child(list.children(entries))
            .child(self.render_stuck_headings(cx));

        div()
            .w(px(width))
            .flex_none()
            .h_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::sidebar_bg())
            .border_r_1()
            .border_color(theme::border())
            .child(
                sidebar_heading()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::muted())
                            .child(if only_starred {
                                "PROJECTS - STARRED"
                            } else {
                                "PROJECTS"
                            }),
                    )
                    .child(
                        div()
                            .flex_none()
                            .flex()
                            .gap_1()
                            .child(self.render_starred_button(cx))
                            .child(icon_button("add-project", Icon::Plus, None).on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.add_project(&AddProject, window, cx)
                                }),
                            )),
                    ),
            )
            .child(list)
            .when(self.config.layout.tabs_in_sidebar(), |el| {
                el.child(self.render_side_tabs(cx))
            })
            .child(self.render_settings_button(cx))
            // After the list, whose stuck headings would cover it.
            .child(edge_handle(Edge::Left))
    }

    fn render_right_sidebar(&self, width: f32, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.panel();
        let folder = self.selected_folder().map(|project| project.name.clone());
        let changes = self
            .selected
            .as_ref()
            .and_then(|path| self.worktree(path))
            .and_then(|w| w.changes());
        // Only a worktree on a branch can be pushed; a detached one can't.
        let push_target = self
            .selected
            .clone()
            .filter(|_| panel == Panel::Changes)
            .filter(|path| {
                self.worktree(path)
                    .is_some_and(|w| w.entry.branch.is_some())
            });
        // Icons, as in VS Code's activity bar: the name and shortcut on
        // hover, and the number of changes beside its icon.
        let panel_tab = |id: &'static str,
                         icon: Icon,
                         tip: String,
                         badge: Option<usize>,
                         this: Panel,
                         cx: &mut Context<Self>| {
            let active = panel == this;
            // They stay where they are in a folder, so nothing moves.
            let off = folder.as_ref().filter(|_| this != Panel::Files);
            let tip = match off {
                Some(folder) => {
                    let name = tip.split("  ").next().unwrap_or_default();
                    format!("{name}: {folder} isn't a Git repository")
                }
                None => tip,
            };
            let off = off.is_some();
            let color = if active {
                theme::text()
            } else {
                theme::faint()
            };
            div()
                .id(id)
                .group(id)
                .h(px(26.))
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .rounded_md()
                .when(off, |el| el.opacity(0.4))
                .when(!off, |el| el.cursor_pointer())
                .when(active, |el| el.bg(theme::selected()))
                .when(!active && !off, |el| el.hover(|s| s.bg(theme::hover())))
                .child(icon.sized(px(16.), color).when(!off, |el| {
                    el.group_hover(id, |s| s.text_color(theme::text()))
                }))
                .when_some(badge, |el, n| {
                    el.child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(color)
                            .group_hover(id, |s| s.text_color(theme::text()))
                            .child(n.to_string()),
                    )
                })
                .tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(tip.clone()).build(window, cx)
                })
                .on_click(cx.listener(move |w, _, window, cx| w.show_panel(this, window, cx)))
        };
        let body = match panel {
            Panel::Changes => self.render_changes_panel(cx),
            Panel::History => self.render_history_panel(cx),
            Panel::Search => {
                let find = self
                    .selected
                    .as_ref()
                    .and_then(|path| self.sessions.get(path))
                    .and_then(|session| session.find.as_ref())
                    .map(|(panel, _)| panel.clone());
                match find {
                    Some(panel) => div().flex_1().min_h_0().child(panel).into_any_element(),
                    None => sidebar_hint("Pick a worktree to search its files.").into_any_element(),
                }
            }
            Panel::Files => {
                let tree = self
                    .selected
                    .as_ref()
                    .and_then(|path| self.sessions.get(path))
                    .and_then(|session| session.tree.as_ref())
                    .map(|(tree, _)| tree.clone());
                match tree {
                    Some(tree) => div().flex_1().min_h_0().child(tree).into_any_element(),
                    None => sidebar_hint("Pick a worktree to see its files.").into_any_element(),
                }
            }
        };
        div()
            .w(px(width))
            .flex_none()
            .h_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::sidebar_bg())
            .border_l_1()
            .border_color(theme::border())
            .child(edge_handle(Edge::Right))
            .child(
                sidebar_heading()
                    .justify_start()
                    .gap_1()
                    .px_3()
                    .child(panel_tab(
                        "panel-files",
                        Icon::Files,
                        format!("Files  {}", shortcut_shift("E")),
                        None,
                        Panel::Files,
                        cx,
                    ))
                    .child(panel_tab(
                        "panel-changes",
                        CHANGES_ICON,
                        format!("Changes  {}", shortcut_shift("G")),
                        changes.filter(|&n| n > 0),
                        Panel::Changes,
                        cx,
                    ))
                    .child(panel_tab(
                        "panel-history",
                        Icon::History,
                        "History".to_string(),
                        None,
                        Panel::History,
                        cx,
                    ))
                    .child(panel_tab(
                        "panel-search",
                        Icon::Search,
                        format!("Search  {}", shortcut_shift("F")),
                        None,
                        Panel::Search,
                        cx,
                    )),
            )
            // The shown panel's own heading: its name, and the buttons that
            // act on it, so the row above holds only the panels.
            .child(
                div()
                    .h(px(28.))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_4()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::muted())
                            .child(match panel {
                                Panel::Files => "FILES",
                                Panel::Changes => "CHANGES",
                                Panel::History => "HISTORY",
                                Panel::Search => "SEARCH",
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            // As in VS Code's explorer: they make it where the
                            // tree's menu would, in the selected folder.
                            .when(
                                panel == Panel::Files && self.selected_tree().is_some(),
                                |el| {
                                    el.child(
                                        icon_button("new-file", Icon::FilePlus, None)
                                            .tooltip(|window, cx| {
                                                gpui_component::tooltip::Tooltip::new("New File")
                                                    .build(window, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_entry(NewEntry::File, window, cx)
                                            })),
                                    )
                                    .child(
                                        icon_button("new-folder", Icon::FolderPlus, None)
                                            .tooltip(|window, cx| {
                                                gpui_component::tooltip::Tooltip::new("New Folder")
                                                    .build(window, cx)
                                            })
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.new_entry(NewEntry::Folder, window, cx)
                                            })),
                                    )
                                },
                            )
                            // Pushing sends these changes, so it's where they're shown.
                            .when_some(push_target, |el, path| {
                                let pushing = self.pushing.contains(&path);
                                let unpushed = self
                                    .sessions
                                    .get(&path)
                                    .map(|s| s.scm.status.unpushed.clone())
                                    .unwrap_or_default();
                                let (count, tip) = push_label(&unpushed, pushing);
                                el.child(
                                    icon_button_tinted(
                                        "push",
                                        Icon::ArrowUp,
                                        count,
                                        if pushing {
                                            theme::faint()
                                        } else {
                                            theme::muted()
                                        },
                                    )
                                    .tooltip(move |window, cx| {
                                        gpui_component::tooltip::Tooltip::new(tip.clone())
                                            .build(window, cx)
                                    })
                                    .on_click(cx.listener(
                                        move |this, _, _, cx| this.push(path.clone(), cx),
                                    )),
                                )
                            })
                            .when(panel == Panel::Search && self.selected.is_some(), |el| {
                                el.child(
                                    icon_button("refresh-search", Icon::RefreshCw, None)
                                        .tooltip(|window, cx| {
                                            gpui_component::tooltip::Tooltip::new("Search Again")
                                                .build(window, cx)
                                        })
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let panel = this
                                                .selected
                                                .as_ref()
                                                .and_then(|path| this.sessions.get(path))
                                                .and_then(|session| session.find.as_ref())
                                                .map(|(panel, _)| panel.clone());
                                            if let Some(panel) = panel {
                                                panel.update(cx, |panel, cx| panel.refresh(cx));
                                            }
                                        })),
                                )
                            })
                            .when(panel == Panel::Changes && self.selected.is_some(), |el| {
                                el.child(
                                    icon_button("refresh-changes", Icon::RefreshCw, None).on_click(
                                        cx.listener(|this, _, _, cx| {
                                            if let Some(path) = this.selected.clone() {
                                                this.load_diff(&path, cx);
                                            }
                                        }),
                                    ),
                                )
                            }),
                    ),
            )
            .child(body)
    }

    /// The worktree's commits, newest first, a page at a time.
    fn render_history_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let hint = || sidebar_hint("Pick a worktree to see its history.").into_any_element();
        let Some(path) = self.selected.clone() else {
            return hint();
        };
        let Some(history) = self.sessions.get(&path).map(|s| &s.history) else {
            return hint();
        };
        if history.commits.is_empty() {
            let (text, is_error) = match &history.load {
                Load::Failed(error) => (error.clone(), true),
                Load::Never => ("Reading the history…".into(), false),
                Load::Done => ("No commits yet.".into(), false),
            };
            return sidebar_hint(text)
                .when(is_error, |el| el.text_color(theme::red()))
                .into_any_element();
        }
        // The Load More button is the last row, so it follows the commits.
        let rows = history.commits.len() + usize::from(history.more());
        let list_path = path.clone();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                uniform_list(
                    "commits",
                    rows,
                    cx.processor(move |this, range: Range<usize>, _window, cx| {
                        this.render_commit_rows(&list_path, range, cx)
                    }),
                )
                .track_scroll(&history.scroll)
                .flex_1()
                // Room for the last row, moved down by the line's gap.
                .pb(px(4. + history.line().map_or(0., |_| BASE_LINE_GAP))),
            )
            .when_some(history.load.error().cloned(), |el, error| {
                el.child(sidebar_hint(error).text_color(theme::red()))
            })
            .into_any_element()
    }

    fn render_commit_rows(
        &self,
        path: &Path,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        // Every row is this tall, the button's too, as `uniform_list` needs.
        const ROW: f32 = 44.;
        let Some(history) = self.sessions.get(path).map(|s| &s.history) else {
            return Vec::new();
        };
        let now = jiff::Zoned::now();
        let line = history.line();
        let start = range.start;
        let row =
            |ix: usize| {
                let Some(commit) = history.commits.get(ix) else {
                    let path = path.to_path_buf();
                    let label = if history.reading.is_some() {
                        "Loading…".to_string()
                    } else {
                        "Load more".to_string()
                    };
                    return div()
                        .h(px(ROW))
                        .px_2()
                        .flex()
                        .items_center()
                        .child(button("history-more", label).on_click(
                            cx.listener(move |this, _, _, cx| this.more_history(&path, cx)),
                        ))
                        .into_any_element();
                };
                div()
                    .id(("commit", ix))
                    .h(px(ROW))
                    // Held to the list's width, so long messages are cut
                    // off rather than running past the edge.
                    .w_full()
                    .overflow_hidden()
                    .px_4()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .child(div().w_full().flex().child(truncated::label(
                        ("commit-subject", ix),
                        format!("commit:{}", commit.id).into(),
                        commit.subject.clone().into(),
                        None,
                        &self.cut_labels,
                    )))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::faint())
                            .truncate()
                            .child(format!(
                                "{} · {} · {}",
                                commit.short,
                                commit.author,
                                history::when(commit.time, &now)
                            )),
                    )
                    .into_any_element()
            };
        range
            .map(|ix| match &line {
                // The list places every row as if there were no gap, so the
                // rows below the line are moved down to make one.
                Some((first, base)) if *first <= ix => {
                    let moved = |ix: usize, top: f32| {
                        let el = div().absolute().top(px(top)).left_0().w_full();
                        el.child(row(ix))
                    };
                    div()
                        .relative()
                        .w_full()
                        .h(px(ROW))
                        // The row above can still show by the gap when the
                        // list takes it to be scrolled away.
                        .when(ix == start && ix > *first, |el| {
                            el.child(moved(ix - 1, BASE_LINE_GAP - ROW))
                        })
                        .child(moved(ix, BASE_LINE_GAP))
                        .when(ix == *first, |el| el.child(base_line(base.clone())))
                        .into_any_element()
                }
                _ => row(ix),
            })
            .collect()
    }

    fn render_project(
        &self,
        project_ix: usize,
        project: &Project,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .id(("project", project_ix))
            .pt(sticky::PROJECT_GAP)
            .child(self.render_project_header(project, None, cx))
            .when(self.is_open(project), |el| {
                el.when_some(project.error.clone(), |el, error| {
                    el.child(
                        div()
                            .ml_5()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(theme::red())
                            .child(error),
                    )
                })
                .when(!project.loaded, |el| {
                    el.child(
                        div()
                            .ml_5()
                            .px_2()
                            .py_1()
                            .text_xs()
                            .text_color(theme::faint())
                            .child("Loading…"),
                    )
                })
                // Worktrees hang from a line under their project's chevron,
                // as files do from their folder.
                .child(
                    div()
                        .ml(px(15.))
                        .pl(px(6.))
                        .border_l_1()
                        .border_color(theme::border())
                        .children(
                            self.listed_worktrees(project)
                                .map(|(ix, w)| self.render_worktree_row(ix, project, w, cx)),
                        ),
                )
            })
    }

    /// A project's name and buttons, in the list or, given where, `stuck` at
    /// the top while its worktrees scroll by (`workspace_sticky.rs`).
    fn render_project_header(
        &self,
        project: &Project,
        stuck: Option<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let root = project.root.clone();
        let settings_root = project.root.clone();
        let workspace = cx.entity().downgrade();
        let menu_root = project.root.clone();
        let menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            type Open = fn(&mut Workspace, PathBuf, &mut Window, &mut Context<Workspace>);
            let item = |label: &'static str, icon: Icon, open: Open| {
                let (workspace, root) = (workspace.clone(), menu_root.clone());
                PopupMenuItem::new(label)
                    .icon(gpui_component::Icon::empty().path(icon.path()))
                    .on_click(move |_, window, cx| {
                        let _ =
                            workspace.update(cx, |this, cx| open(this, root.clone(), window, cx));
                    })
            };
            menu.item(item(
                "New Worktree…",
                Icon::Plus,
                Workspace::open_new_worktree,
            ))
            .item(item("Clean Up…", Icon::Trash, Workspace::open_clean_up))
            .item(item(
                "Project Settings…",
                Icon::Settings,
                Workspace::open_settings,
            ))
        };
        let arrow = if self.is_open(project) {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };

        div()
            .id("header")
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(arrow.view(theme::muted()))
            .group("project-header")
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(project.name.clone()),
            )
            // The project's actions, out of the way until hovered.
            .child({
                let root = project.root.clone();
                icon_button("new-worktree", Icon::Plus, None)
                    .invisible()
                    .group_hover("project-header", |s| s.visible())
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new(format!(
                            "New worktree  {}",
                            shortcut("N")
                        ))
                        .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_new_worktree(root.clone(), window, cx)
                    }))
            })
            .child(
                icon_button("project-settings", Icon::Settings, None)
                    .invisible()
                    .group_hover("project-header", |s| s.visible())
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new("Project settings").build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.open_settings(settings_root.clone(), window, cx)
                    })),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                let open = this.toggle_open(&root, cx);
                if let Some(line) = stuck.filter(|_| !open) {
                    this.scroll_to_project(&root, line);
                }
            }))
            .context_menu(menu)
    }

    fn render_worktree_row(
        &self,
        ix: usize,
        project: &Project,
        worktree: &Worktree,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = worktree.entry.path.clone();
        let is_selected = self.selected.as_ref() == Some(&path);
        let dot = self.dot(&path, cx);
        let label = worktree.entry.label();
        let missing = !worktree.is_live();
        let gone = worktree.gone;
        let is_main = worktree.entry.is_main;
        let starred = self.is_starred(project, &path);
        let star_label = if starred {
            "Unstar Worktree"
        } else {
            "Star Worktree"
        };
        let can_rename = Self::branch_to_rename(worktree).is_some();
        let renaming = self.renaming_of(&path);
        let menu_path = path.clone();
        let menu_label = label.clone();
        let menu_workspace = cx.entity().downgrade();
        let menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            let path = menu_path.clone();
            // The name as the list shows it, and the real path (no `~`), so
            // it works wherever it's pasted.
            let name = menu_label.clone();
            let full = path.to_string_lossy().into_owned();
            let copy_icon = || gpui_component::Icon::new(gpui_component::IconName::Copy);
            let (workspace, star_path) = (menu_workspace.clone(), path.clone());
            let (rename_in, rename_path) = (menu_workspace.clone(), path.clone());
            let menu = menu
                .item(
                    PopupMenuItem::new(star_label)
                        .icon(gpui_component::Icon::empty().path(Icon::Star.path()))
                        .on_click(move |_, _, cx| {
                            let _ = workspace.update(cx, |w, cx| w.toggle_star(&star_path, cx));
                        }),
                )
                .when(can_rename, |menu| {
                    menu.item(
                        PopupMenuItem::new("Rename…")
                            .icon(gpui_component::Icon::empty().path(Icon::Pencil.path()))
                            .on_click(move |_, window, cx| {
                                let _ = rename_in
                                    .update(cx, |w, cx| w.start_rename(&rename_path, window, cx));
                            }),
                    )
                })
                .separator()
                .item(
                    PopupMenuItem::new("Copy Worktree Name")
                        .icon(copy_icon())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(name.clone()))
                        }),
                )
                .item(
                    PopupMenuItem::new("Copy Worktree Path")
                        .icon(copy_icon())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(full.clone()))
                        }),
                );
            // The main worktree is the repository itself: Git won't delete it.
            if is_main {
                return menu;
            }
            menu.separator().item(if gone {
                PopupMenuItem::new("Close Its Tabs…")
                    .icon(gpui_component::Icon::empty().path(Icon::X.path()))
                    .action(Box::new(CloseGoneWorktree { path }))
            } else {
                PopupMenuItem::new("Delete Worktree…")
                    .icon(gpui_component::Icon::empty().path(Icon::Trash.path()))
                    .danger()
                    .action(Box::new(DeleteWorktree { path }))
            })
        };
        let menu_open = self.worktree_menu.as_ref() == Some(&path);
        let options = self.row_options(("worktree-options", ix), &path, menu.clone(), cx);

        let terminals = self
            .sessions
            .get(&path)
            .map_or(0, |s| s.terminals().count());
        let details = if self.deleting.contains(&path) {
            Some("Deleting…".to_string())
        } else if self.removing.contains(&path) {
            Some("Checking…".to_string())
        } else {
            worktree_details(terminals, worktree.changes())
        };
        // After the name: a house for the main worktree, and its star.
        let marks: Vec<_> = [
            is_main.then(|| (Icon::House, theme::faint())),
            starred.then(|| (Icon::Star, theme::yellow())),
        ]
        .into_iter()
        .flatten()
        .collect();
        let row = div()
            .id(("worktree", ix))
            .debug_selector({
                let label = label.clone();
                move || format!("worktree-{label}")
            })
            .group("worktree-row")
            .flex()
            .flex_col()
            .px_2()
            .py_1()
            .relative()
            .rounded_md()
            .when(is_selected, |el| el.bg(theme::selected()))
            .when(!is_selected && !menu_open, |el| {
                el.hover(|s| s.bg(theme::hover()))
            })
            .when(!is_selected && menu_open, |el| el.bg(theme::hover()))
            // The name, its whole self on hover when it doesn't fit, then its
            // marks just after it, so every name starts in the same place.
            .child(
                div()
                    .relative()
                    .flex()
                    .items_center()
                    .child(
                        truncated::label(
                            ("worktree-name", ix),
                            crate::paths::display(&path).into(),
                            label.into(),
                            (!marks.is_empty()).then(|| {
                                const GAP: f32 = 6.;
                                const SIZE: f32 = 13.;
                                let width = px((GAP + SIZE) * marks.len() as f32);
                                let marks = marks.into_iter().map(|(icon, color)| {
                                    icon.sized(px(SIZE), color).ml(px(GAP)).into_any_element()
                                });
                                let marks = div().flex_none().flex().children(marks);
                                (marks.into_any_element(), width)
                            }),
                            &self.cut_labels,
                        )
                        .when(missing, |el| el.text_color(theme::faint()).line_through())
                        .when(renaming.is_some(), |el| el.invisible()),
                    )
                    // Over the name, which still takes its room, and wider by
                    // its own edge, so typing starts where the name did and
                    // nothing moves.
                    .when_some(renaming, |el, renaming| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .bottom_0()
                                .left(px(-5.))
                                .right(px(-5.))
                                .flex()
                                .items_center()
                                .child(renaming.input.clone()),
                        )
                    }),
            );
        // Why the name typed won't do, in place of the details, on as many
        // lines as it takes.
        if let Some(error) = renaming.and_then(|renaming| renaming.error.clone()) {
            let error = div()
                .debug_selector(|| "rename-error".into())
                .text_xs()
                .text_color(theme::red())
                .child(error);
            return row.child(error).into_any_element();
        }
        // What's in it, smaller, under the name: its terminals, led by
        // the status dot while one is working or needs a look, and how
        // many files changed.
        let row = row.when_some(details, |el, details| {
            el.child(row_details(("worktree-status", ix), dot, details))
        });
        // A click in the field is for its text, not to open the worktree.
        if renaming.is_some() {
            return row.into_any_element();
        }
        row.cursor_pointer()
            .child(options)
            .on_click(cx.listener(move |this, _, window, cx| this.select(path.clone(), window, cx)))
            .context_menu(menu)
            .into_any_element()
    }

    /// The ⋮ of a worktree's or folder's row, which opens `menu`.
    fn row_options(
        &self,
        id: impl Into<gpui::ElementId>,
        path: &Path,
        menu: impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static,
        cx: &mut Context<Self>,
    ) -> gpui::Div {
        let menu_open = self.worktree_menu.as_deref() == Some(path);
        let workspace = cx.entity().downgrade();
        let open_path = path.to_path_buf();
        // Over the row's right end, where the count is, so showing it
        // moves nothing. Its background covers what's beneath.
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .right(px(4.))
            .flex()
            .items_center()
            .rounded_md()
            .bg(if self.selected.as_deref() == Some(path) {
                theme::selected()
            } else {
                theme::hover()
            })
            .when(!menu_open, |el| {
                el.invisible().group_hover("worktree-row", |s| s.visible())
            })
            .child(
                Button::new(id)
                    .ghost()
                    .xsmall()
                    .icon(gpui_component::Icon::empty().path(Icon::EllipsisVertical.path()))
                    .dropdown_menu_with_anchor(gpui::Anchor::TopRight, menu)
                    // Kept visible while its menu is open, though the
                    // pointer has left the row.
                    .on_open_change(move |open, _, cx| {
                        let open_path = open_path.clone();
                        let open = *open;
                        let _ = workspace.update(cx, |w, cx| {
                            w.worktree_menu = open.then_some(open_path);
                            cx.notify();
                        });
                    }),
            )
    }

    /// The middle of the window, `width` wide.
    fn render_main(&mut self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let notice = self.notice.as_ref().map(|notice| {
            div()
                .flex()
                .items_start()
                .gap_3()
                .px_4()
                .py_2()
                .border_b_1()
                .border_color(theme::border())
                .bg(theme::panel_bg())
                // Git's output can run to many lines: past a few, it
                // scrolls, so the view below keeps its room.
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .id("notice-text")
                                .max_h(px(96.))
                                .overflow_y_scroll()
                                .text_color(if notice.is_error {
                                    theme::red()
                                } else {
                                    theme::muted()
                                })
                                .child(notice.text.clone()),
                        )
                        // What failed, as a command to paste in a terminal,
                        // where a prompt (a key's passphrase, say) can be
                        // answered.
                        .when_some(notice.command.clone(), |el, command| {
                            el.child(
                                div().flex().child(
                                    icon_button(
                                        "copy-command",
                                        Icon::Copy,
                                        Some("Copy a command to run it in a terminal".into()),
                                    )
                                    .tooltip(move |window, cx| {
                                        gpui_component::tooltip::Tooltip::new(command.clone())
                                            .build(window, cx)
                                    })
                                    .on_click({
                                        let command = notice.command.clone().unwrap_or_default();
                                        move |_, _, cx| {
                                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                                command.to_string(),
                                            ))
                                        }
                                    }),
                                ),
                            )
                        }),
                )
                .child({
                    // The whole message, to paste where it can be looked into.
                    let text = notice.text.clone();
                    let copied = self.notice_copied.as_ref() == Some(&text);
                    icon_button(
                        "copy-notice",
                        if copied { Icon::Check } else { Icon::Copy },
                        None,
                    )
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(if copied {
                            "Copied"
                        } else {
                            "Copy"
                        })
                        .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(text.to_string()));
                        this.notice_copied = Some(text.clone());
                        cx.notify();
                        let shown = text.clone();
                        cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(Duration::from_secs(2)).await;
                            let _ = this.update(cx, |this, cx| {
                                if this.notice_copied.as_ref() == Some(&shown) {
                                    this.notice_copied = None;
                                    cx.notify();
                                }
                            });
                        })
                        .detach();
                    }))
                })
                .child(icon_button("dismiss", Icon::X, None).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    },
                )))
        });

        let Some(path) = self.selected.clone() else {
            return div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .px_4()
                        .pt_3()
                        .child(self.sidebar_toggle(Edge::Left, cx))
                        .child(self.sidebar_toggle(Edge::Right, cx)),
                )
                .children(notice)
                .child(self.render_welcome(cx))
                .into_any_element();
        };

        let label = self.worktree_label(&path);
        let project = self
            .project_of(&path)
            .and_then(|root| self.project(root))
            .filter(|p| !p.is_folder())
            .map(|p| p.name.clone());

        let header = div()
            .flex()
            .items_center()
            .gap_3()
            .px_4()
            .pt_3()
            .pb_2()
            .child(self.sidebar_toggle(Edge::Left, cx))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    // The project first: worktrees of different projects often
                    // share a branch name.
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_lg()
                            .when_some(project, |el, project| {
                                el.child(
                                    div()
                                        .flex_none()
                                        .max_w(gpui::relative(0.5))
                                        .truncate()
                                        .text_color(theme::muted())
                                        .child(project),
                                )
                                .child(div().flex_none().text_color(theme::faint()).child("/"))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(label),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::faint())
                            .truncate()
                            .child(crate::paths::display(&path)),
                    ),
            )
            .child({
                let path = path.clone();
                // An icon, beside the sidebar toggle, with its name on hover.
                icon_button("reveal", Icon::FolderOpen, None)
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new(REVEAL_LABEL).build(window, cx)
                    })
                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path)))
            })
            .child(self.sidebar_toggle(Edge::Right, cx));

        let tab_bar = if self.config.layout.tabs_in_sidebar() {
            // Only the line under the heading.
            div()
                .h(px(1.))
                .flex_none()
                .bg(theme::border())
                .into_any_element()
        } else {
            self.render_tab_rows(&path, width, cx)
        };
        let body = self.render_panes(&path, width, cx);
        let tab_drop = self.render_tab_drop(&path, width);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .child(tab_bar)
            .when(self.failed_restores(&path) > 0, |el| {
                let count = self.failed_restores(&path);
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .px_2()
                        .gap_2()
                        .text_sm()
                        .text_color(theme::yellow())
                        .child(format!("Couldn't restore {}.", plural(count, "terminal")))
                        .child(
                            button("manage-failed-restores", "Retry or forget…").on_click(
                                cx.listener(move |this, _, window, cx| {
                                    this.manage_failed_restores(&path, window, cx);
                                }),
                            ),
                        ),
                )
            })
            .children(notice)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .on_any_mouse_down(
                        cx.listener(|this, _, window, cx| this.content_pressed(window, cx)),
                    )
                    .on_drag_move(cx.listener(Self::tab_dragged))
                    .child(body)
                    .children(tab_drop)
                    // Last, so it hears before what it's over does.
                    .child(self.drop_listener(cx)),
            )
            .on_drag_move(cx.listener(Self::resize_panes))
            .into_any_element()
    }

    /// What a tab holds, or what to open when there's none. A `tight`
    /// terminal goes without its margin.
    fn render_item(
        &self,
        path: &Path,
        item: Option<Item>,
        tight: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match item {
            Some(Item::Terminal { view, .. }) => div()
                .size_full()
                .bg(view.read(cx).background())
                .when(!tight, |el| el.pl_2())
                .pt_1()
                .child(view)
                .into_any_element(),
            Some(Item::Editor(editor)) => editor.into_any_element(),
            Some(Item::Local) => self.render_changes(path, Review::Local, cx),
            Some(Item::Since) => self.render_changes(path, Review::Since, cx),
            None => {
                let (terminal_path, changes_path) = (path.to_path_buf(), path.to_path_buf());
                let is_folder = self.is_folder(path);
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme::muted())
                    .child(if is_folder {
                        "Nothing open in this folder."
                    } else {
                        "Nothing open in this worktree."
                    })
                    .child(
                        button(
                            "first-terminal",
                            format!("Open a terminal ({})", shortcut("T")),
                        )
                        .text_color(theme::accent())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_terminal(&terminal_path, window, cx)
                            },
                        )),
                    )
                    .when(!is_folder, |el| {
                        el.child(
                            button(
                                "first-changes",
                                format!("See the changes ({})", shortcut_shift("G")),
                            )
                            .text_color(theme::accent())
                            .on_click(cx.listener(
                                move |this, _, window, cx| {
                                    this.open_review(&changes_path, Review::Local, None, window, cx)
                                },
                            )),
                        )
                    })
                    .into_any_element()
            }
        }
    }

    /// A small picture of the window with that side's sidebar filled in
    /// when it's open, as in other editors.
    fn sidebar_toggle(&self, edge: Edge, cx: &mut Context<Self>) -> impl IntoElement {
        let layout = self.config.layout;
        let (open, id) = match edge {
            Edge::Left => (layout.left.open, "toggle-left"),
            Edge::Right => (layout.right.open, "toggle-right"),
        };
        // Brighter while its sidebar is open, as in VS Code and Zed.
        let color = if open { theme::muted() } else { theme::faint() };
        let icon = match edge {
            Edge::Left => Icon::PanelLeft,
            Edge::Right => Icon::PanelRight,
        };
        // The button that installs an update is in the left sidebar.
        let hides_update = edge == Edge::Left && !open && updates::on_offer(cx).is_some();
        icon_button_tinted(id, icon, None, color)
            .debug_selector(move || id.into())
            .relative()
            .when(hides_update, |el| {
                el.child(corner_dot(theme::accent()).debug_selector(|| "hidden-update".into()))
                    .tooltip(|window, cx| {
                        gpui_component::tooltip::Tooltip::new("Show the sidebar: there's an update")
                            .build(window, cx)
                    })
            })
            .on_click(cx.listener(move |this, _, window, cx| this.toggle_sidebar(edge, window, cx)))
    }

    fn render_changes(&self, path: &Path, review: Review, cx: &mut Context<Self>) -> AnyElement {
        let empty = DiffState::default();
        let session = self.sessions.get(path);
        let diff = session.map(|s| s.review(review)).unwrap_or(&empty);

        let message = |text: SharedString, color: Hsla| {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(color)
                .child(text)
                .into_any_element()
        };
        if let Some((text, is_error)) = diff.placeholder(review) {
            let color = if is_error {
                theme::red()
            } else {
                theme::muted()
            };
            let conflicts = session.map_or(0, |s| s.scm.status.conflicts.len());
            let text = match conflicts {
                0 => text,
                _ if review == Review::Since || is_error || diff.load == Load::Never => text,
                1 => "One file has merge conflicts. Resolve it, then stage it from the CHANGES \
                      panel."
                    .into(),
                n => format!(
                    "{n} files have merge conflicts. Resolve them, then stage them from the \
                     CHANGES panel."
                )
                .into(),
            };
            return message(text, color);
        }

        // Only the rows on screen are drawn: a big change has hundreds of
        // thousands of lines. Long ones wrap, so rows differ in height.
        let path = path.to_path_buf();
        let headers = self.file_headers(path.clone(), review, cx);
        let keep_top_row = self.keep_top_row(path.clone(), review, cx);
        let list = gpui::list(
            diff.scroll.0.clone(),
            cx.processor(move |this, ix: usize, _window, cx| {
                this.render_diff_row(&path, review, ix, cx)
            }),
        )
        .size_full();
        // The font is set out here: a list doesn't pass its own on to its rows.
        let list = div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_hidden()
            .font_family(theme::mono_font())
            .text_xs()
            .child(keep_top_row)
            .child(list)
            .child(headers);
        div()
            .size_full()
            .flex()
            .flex_col()
            .when_some(
                diff.problem.clone().filter(|_| review == Review::Since),
                |el, problem| {
                    el.child(
                        div()
                            .px_3()
                            .py_1()
                            .text_xs()
                            .text_color(theme::yellow())
                            .border_b_1()
                            .border_color(theme::border())
                            .child(problem),
                    )
                },
            )
            .child(list)
            .into_any_element()
    }

    /// Shows a large file or releases its share of the expansion budget.
    fn toggle_file_diff(
        &mut self,
        worktree: &Path,
        review: Review,
        file: PathBuf,
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.sessions.get_mut(worktree) {
            let expanded = &mut session.review_mut(review).expanded;
            if !expanded.remove(&file) {
                expanded.insert(file);
            }
            self.load_diff(worktree, cx);
            cx.notify();
        }
    }

    /// Keeps some of the row at the top in view when it's got shorter: a
    /// reload can shorten it, and a wider window unwraps it, and as far into
    /// it as before is then past its end. Goes before the list, so it's laid
    /// out in the right place to begin with.
    fn keep_top_row(
        &self,
        worktree: PathBuf,
        review: Review,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        gpui::canvas(
            move |bounds, window, cx| {
                let top = workspace.update(cx, |this, cx| {
                    let scroll = &this.sessions.get(&worktree)?.review(review).scroll;
                    let (scroll, top) = (scroll.0.clone(), scroll.logical_scroll_top());
                    let within = top.offset_in_item > px(0.) && top.item_ix < scroll.item_count();
                    within.then(|| {
                        let row = this.render_diff_row(&worktree, review, top.item_ix, cx);
                        (scroll, top, row)
                    })
                });
                let Ok(Some((scroll, mut top, mut row))) = top else {
                    return;
                };
                let room = gpui::size(
                    gpui::AvailableSpace::Definite(bounds.size.width),
                    gpui::AvailableSpace::MinContent,
                );
                let height = row.layout_as_root(room, window, cx).height;
                if top.offset_in_item >= height {
                    top.offset_in_item = (height - DIFF_LINE_HEIGHT).max(px(0.));
                    scroll.scroll_to(top);
                }
            },
            |_, _, _, _| {},
        )
        .absolute()
        .inset_0()
    }

    /// Draws the headers of the files on screen over the diff's list, which
    /// goes before this: where they go depends on how it was just laid out.
    fn file_headers(
        &self,
        worktree: PathBuf,
        review: Review,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        gpui::canvas(
            move |bounds, window, cx| {
                let mut headers = workspace
                    .update(cx, |this, cx| {
                        this.render_file_headers(&worktree, review, bounds.size, cx)
                    })
                    .unwrap_or_else(|_| gpui::Empty.into_any_element());
                headers.layout_as_root(bounds.size.into(), window, cx);
                headers.prepaint_at(bounds.origin, window, cx);
                headers
            },
            |_, mut headers, window, cx| headers.paint(window, cx),
        )
        .absolute()
        .inset_0()
    }

    /// The headers of the files on screen, placed by [`header_places`].
    fn render_file_headers(
        &self,
        worktree: &Path,
        review: Review,
        size: gpui::Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(session) = self.sessions.get(worktree) else {
            return gpui::Empty.into_any_element();
        };
        let diff = session.review(review);
        // Beside both sidebars in a small window, the name needs the room
        // more than the counts, which the panel has too.
        let narrow = size.width < px(480.);
        let list_top = diff.scroll.viewport_bounds().top();
        let places = header_places(
            &diff.rows,
            &diff.file_rows,
            diff.scroll.logical_scroll_top().item_ix,
            size.height,
            |row| Some(diff.scroll.bounds_for_item(row)?.top() - list_top),
        );
        div()
            .size_full()
            .children(places.into_iter().filter_map(|(f, y)| {
                let header = self.render_file_header(worktree, session, review, f, narrow, cx)?;
                Some(header.absolute().top(y).left_0().w_full().h(HEADER_HEIGHT))
            }))
            .into_any_element()
    }

    /// A file's header in the diff: its name, what changed, and what can be
    /// done to it.
    fn render_file_header(
        &self,
        worktree: &Path,
        session: &Session,
        review: Review,
        f: usize,
        narrow: bool,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        let diff = session.review(review);
        let file = diff.files.get(f)?;
        let staged = f < diff.staged;
        let part = if staged {
            scm_panel::Part::Staged
        } else {
            scm_panel::Part::Unstaged
        };
        let local = review == Review::Local;
        let busy = local && session.scm.is_pending(part, &file.path);
        let submodule = session.scm.status.submodules.contains(&file.path);
        let actions: &[(&'static str, scm_panel::Verb)] = if !local || busy {
            &[]
        } else if staged {
            &[("Unstage", scm_panel::Verb::Unstage)]
        } else if submodule {
            &[("Stage", scm_panel::Verb::Stage)]
        } else {
            &[
                ("Discard", scm_panel::Verb::Discard),
                ("Stage", scm_panel::Verb::Stage),
            ]
        };
        // There's no file to open once it's deleted, and a submodule is a
        // folder.
        let opens = file.status != FileStatus::Deleted && !submodule;
        let picked = diff
            .picked_file
            .as_ref()
            .is_some_and(|(path, in_staged)| *path == file.path && *in_staged == staged);
        let folder = match &file.old_path {
            Some(old) => format!("{} (was {})", file.folder(), old.to_string_lossy())
                .trim_start()
                .to_string(),
            None => file.folder(),
        };
        let full_path: SharedString = match &file.old_path {
            Some(old) => format!("{} → {}", old.to_string_lossy(), file.label()).into(),
            None => file.label().into(),
        };
        let id = |name| scm_panel::identity_id(name, (staged, &file.path));
        let label = file.label();
        let open_label = label.clone();
        let header = div()
            .id(id("diff-header"))
            .debug_selector(move || format!("diff-header-{label}"))
            // The lines it covers don't get its clicks; the wheel still
            // scrolls them.
            .block_mouse_except_scroll()
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .bg(theme::selected())
            .border_y_1()
            .border_color(theme::border())
            .font_family(theme::UI_FONT)
            .text_sm()
            .whitespace_nowrap()
            .when(picked, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .bottom_0()
                        .w(px(3.))
                        .bg(theme::accent()),
                )
            })
            .child(file_icons::file_icon(&file.path))
            .child(
                // The name gives way last, as in the panel's rows.
                div()
                    .id(id("diff-header-name"))
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .when(file.status == FileStatus::Deleted, |el| el.line_through())
                            .child(file.name()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme::muted())
                            .child(folder),
                    )
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(full_path.clone()).build(window, cx)
                    }),
            )
            .when(!narrow, |el| {
                el.child(scm_panel::change_counts(file).flex_none().text_xs())
            })
            .child(
                div()
                    .flex_none()
                    .text_xs()
                    .text_color(status_color(file.status))
                    .child(if busy { "…" } else { file.status.letter() }),
            )
            .when(diff.expanded.contains(&file.path), |el| {
                let (worktree, file) = (worktree.to_path_buf(), file.path.clone());
                el.child(
                    button(id("collapse-diff"), "Collapse").on_click(cx.listener(
                        move |this, _, _, cx| {
                            this.toggle_file_diff(&worktree, review, file.clone(), cx)
                        },
                    )),
                )
            })
            .children(actions.iter().map(|&(label, verb)| {
                let worktree = worktree.to_path_buf();
                let target = scm_panel::Target::File(file.path.clone());
                let make = if verb == scm_panel::Verb::Discard {
                    danger_button
                } else {
                    button
                };
                make(id(label), label).on_click(cx.listener(move |this, _, window, cx| {
                    this.act(&worktree, part, target.clone(), verb, window, cx)
                }))
            }))
            .when(opens, |el| {
                let (worktree, file) = (worktree.to_path_buf(), file.path.clone());
                el.child(
                    icon_button(
                        id("open-file"),
                        Icon::FileText,
                        (!narrow).then(|| "Open File".into()),
                    )
                    .when(narrow, |el| {
                        el.tooltip(|window, cx| {
                            gpui_component::tooltip::Tooltip::new("Open File").build(window, cx)
                        })
                    })
                    .debug_selector(move || format!("open-file-{open_label}"))
                    .border_1()
                    .border_color(theme::faint())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_file(&worktree, &file, window, cx)
                    })),
                )
            });
        Some(header)
    }

    fn render_diff_row(
        &self,
        path: &Path,
        review: Review,
        ix: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(session) = self.sessions.get(path) else {
            return gpui::Empty.into_any_element();
        };
        let diff = session.review(review);
        let Some(row) = diff.rows.get(ix) else {
            return gpui::Empty.into_any_element();
        };
        // In the Changes tab, what can be done to a file or a hunk, by
        // where it is: staged or not.
        let local = review == Review::Local;
        let section = |f: usize| {
            if f < diff.staged {
                scm::Section::Staged
            } else {
                scm::Section::Unstaged
            }
        };
        let part = |f: usize| match section(f) {
            scm::Section::Staged => scm_panel::Part::Staged,
            scm::Section::Unstaged => scm_panel::Part::Unstaged,
        };
        let pending = |f: usize| {
            diff.files
                .get(f)
                .is_some_and(|file| session.scm.is_pending(part(f), &file.path))
        };
        let number = |n: Option<u32>| {
            div()
                .w(px(44.))
                .flex_none()
                .pr_2()
                .flex()
                .justify_end()
                .text_color(theme::faint())
                .child(n.map(|n| n.to_string()).unwrap_or_default())
        };
        let base = div()
            .id(scm_panel::diff_row_id(diff, row))
            .w_full()
            .min_h(DIFF_LINE_HEIGHT)
            .flex()
            .items_center();
        match row {
            Row::Section(section, _) => {
                let (title, count) = match section {
                    scm::Section::Staged => ("Staged Changes", diff.staged),
                    scm::Section::Unstaged => {
                        ("Changes", diff.files.len().saturating_sub(diff.staged))
                    }
                };
                let worktree = path.to_path_buf();
                let actions: &[(&'static str, scm_panel::Verb)] = match section {
                    scm::Section::Staged => &[("Unstage All", scm_panel::Verb::Unstage)],
                    scm::Section::Unstaged => &[
                        ("Discard All", scm_panel::Verb::Discard),
                        ("Stage All", scm_panel::Verb::Stage),
                    ],
                };
                let part = match section {
                    scm::Section::Staged => scm_panel::Part::Staged,
                    scm::Section::Unstaged => scm_panel::Part::Unstaged,
                };
                base.h(DIFF_LINE_HEIGHT)
                    .px_3()
                    .gap_2()
                    .whitespace_nowrap()
                    .bg(theme::sidebar_bg())
                    .border_t_1()
                    .border_color(theme::border())
                    .font_family(theme::UI_FONT)
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::muted())
                            .child(format!("{title} · {}", plural(count, "file"))),
                    )
                    .children(actions.iter().enumerate().map(|(n, &(label, verb))| {
                        let worktree = worktree.clone();
                        let make = if verb == scm_panel::Verb::Discard {
                            danger_button
                        } else {
                            button
                        };
                        make(
                            scm_panel::identity_id("section-action", (section, n)),
                            label,
                        )
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.act(&worktree, part, scm_panel::Target::All, verb, window, cx)
                        }))
                        .into_any_element()
                    }))
                    .into_any_element()
            }
            // `render_file_headers` draws over these.
            Row::File(_) => base.h(HEADER_HEIGHT).into_any_element(),
            Row::Note(f) => {
                let file = &diff.files[*f];
                let expanded = diff.expanded.contains(&file.path);
                let reading = !diff.reading.is_idle();
                let opening = reading && expanded;
                let text = if file.binary {
                    "Binary file, not shown".to_string()
                } else if file.status == FileStatus::Staged {
                    "Changed in what's staged or committed, but the file on disk is as \
                             it was at the base"
                        .to_string()
                } else if let Some(diff::Unread::TooLarge(bytes)) = file.unread {
                    format!("New file of {}, too big to show", file_size(bytes))
                } else if expanded && !reading && file.collapsed {
                    "Expanded diff budget exhausted".to_string()
                } else if let Some(diff::Unread::Later(bytes)) = file.unread {
                    format!("New file of {}, not read yet", file_size(bytes))
                } else if file.status == FileStatus::StagedRemoval && !file.collapsed {
                    String::new()
                } else {
                    format!(
                        "{} changed lines, not shown",
                        file.additions + file.deletions
                    )
                };
                let text = if file.status == FileStatus::StagedRemoval {
                    let status = "Staged deletion · untracked file on disk";
                    if text.is_empty() {
                        status.to_string()
                    } else {
                        format!("{status} · {text}")
                    }
                } else {
                    text
                };
                base.px_3()
                    .gap_3()
                    .text_color(theme::muted())
                    .child(text)
                    .when(file.collapsed && (!expanded || opening), |el| {
                        let worktree = path.to_path_buf();
                        let name = file.path.clone();
                        el.child(if opening {
                            div()
                                .text_color(theme::faint())
                                .child("Loading…")
                                .into_any_element()
                        } else {
                            button(scm_panel::identity_id("show-diff", &name), "Show diff")
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.toggle_file_diff(&worktree, review, name.clone(), cx)
                                }))
                                .into_any_element()
                        })
                    })
                    .into_any_element()
            }
            Row::Hidden(f) => base
                .px_3()
                .text_color(theme::muted())
                .child(format!(
                    "{} more lines not shown",
                    diff.files[*f].hidden_lines
                ))
                .into_any_element(),
            Row::Hunk(f, h) => {
                let file = &diff.files[*f];
                // What it is, not where: a reload moves it about.
                let id = scm_panel::HunkId::at(diff, *f, *h);
                let verbs: &[(&'static str, scm::HunkAction)] =
                    if !local || pending(*f) || !scm::hunks_allowed(file) || id.is_none() {
                        &[]
                    } else if section(*f) == scm::Section::Staged {
                        &[("Unstage", scm::HunkAction::Unstage)]
                    } else {
                        &[
                            ("Discard", scm::HunkAction::Discard),
                            ("Stage", scm::HunkAction::Stage),
                        ]
                    };
                // With lines picked, the buttons take only those.
                let picked = session
                    .scm
                    .picked_in(diff, *f, *h)
                    .map_or(0, |p| p.lines.len());
                let what = match picked {
                    0 => "Hunk".to_string(),
                    n => plural(n, "Line"),
                };
                base.h(DIFF_LINE_HEIGHT)
                    .px_3()
                    .gap_2()
                    .whitespace_nowrap()
                    .bg(theme::hunk_bg())
                    .text_color(theme::accent().opacity(0.8))
                    // Cut short if long, so the buttons stay in view.
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .child(display_text(&file.hunks[*h].header)),
                    )
                    .children(verbs.iter().enumerate().map(|(n, &(verb, action))| {
                        let (worktree, id) = (path.to_path_buf(), id.clone());
                        let make = if action == scm::HunkAction::Discard {
                            danger_button
                        } else {
                            button
                        };
                        let element = scm_panel::identity_id("hunk-action", (&id, n));
                        make(element, format!("{verb} {what}"))
                            .py_0()
                            .text_xs()
                            .font_family(theme::UI_FONT)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                if let Some(id) = &id {
                                    this.act_on_hunk(&worktree, id, action, window, cx)
                                }
                            }))
                            .into_any_element()
                    }))
                    .when(picked > 0, |el| {
                        let worktree = path.to_path_buf();
                        el.child(
                            button(scm_panel::identity_id("hunk-clear", &id), "Clear")
                                .py_0()
                                .text_xs()
                                .font_family(theme::UI_FONT)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.clear_picked(&worktree, cx)
                                })),
                        )
                    })
                    .into_any_element()
            }
            Row::Line(f, h, l) => {
                let line = &diff.files[*f].hunks[*h].lines[*l];
                let (sign, bg, color, word_bg) = match line.kind {
                    LineKind::Added => (
                        "+",
                        Some(theme::added_bg()),
                        theme::text(),
                        theme::added_word_bg(),
                    ),
                    LineKind::Removed => (
                        "-",
                        Some(theme::removed_bg()),
                        theme::text(),
                        theme::removed_word_bg(),
                    ),
                    LineKind::Context => (" ", None, theme::muted(), theme::hover()),
                    LineKind::Note => (" ", None, theme::faint(), theme::hover()),
                };
                let syntax = diff
                    .colors
                    .get(*f)
                    .and_then(Option::as_ref)
                    .and_then(|hunks| hunks.get(*h)?.get(*l))
                    .into_iter()
                    .flatten()
                    .map(|(range, ix)| {
                        let mut style = highlight::style(*ix);
                        // Unchanged lines stay quieter than changes.
                        if line.kind == LineKind::Context {
                            style.fade_out = Some(0.3);
                        }
                        (range.start as usize..range.end as usize, style)
                    });
                let words = line.emphasis.iter().map(|range| {
                    (
                        range.clone(),
                        gpui::HighlightStyle {
                            background_color: Some(word_bg),
                            ..Default::default()
                        },
                    )
                });
                let highlights: Vec<_> = gpui::combine_highlights(syntax, words).collect();
                let (text, highlights) = display_line(&line.text, line.cut, &highlights);
                // In the Changes tab a changed line can be picked,
                // to take it on its own: click, or Shift-click for
                // a range.
                let pickable = local
                    && matches!(line.kind, LineKind::Added | LineKind::Removed)
                    && !pending(*f)
                    && scm::hunks_allowed(&diff.files[*f]);
                let picked = pickable
                    && session
                        .scm
                        .picked_in(diff, *f, *h)
                        .is_some_and(|p| p.lines.contains(l));
                let hunk = pickable
                    .then(|| scm_panel::HunkId::at(diff, *f, *h))
                    .flatten();
                let base = if let Some(hunk) = hunk {
                    let (worktree, l) = (path.to_path_buf(), *l);
                    base.cursor_pointer().on_click(cx.listener(
                        move |this, event: &gpui::ClickEvent, _, cx| {
                            let range = event.modifiers().shift;
                            this.pick_line(&worktree, &hunk, l, range, cx)
                        },
                    ))
                } else {
                    base
                };
                let sign_color = if picked {
                    theme::accent()
                } else {
                    theme::faint()
                };
                let bg = if picked {
                    Some(match line.kind {
                        LineKind::Added => theme::added_word_bg(),
                        _ => theme::removed_word_bg(),
                    })
                } else {
                    bg
                };
                base.items_start()
                    .line_height(DIFF_LINE_HEIGHT)
                    .when_some(bg, |el, bg| el.bg(bg))
                    // Every line has the bar's room, so a pick
                    // doesn't move its text.
                    .when(local, |el| {
                        el.border_l_2().border_color(if picked {
                            theme::accent()
                        } else {
                            gpui::transparent_black()
                        })
                    })
                    .child(number(line.old))
                    .child(number(line.new))
                    .child(
                        div()
                            .w(px(16.))
                            .flex_none()
                            .text_color(sign_color)
                            .child(sign),
                    )
                    .child(
                        // Wrapped under itself, beside the numbers.
                        div()
                            .flex_1()
                            .min_w_0()
                            .pr_4()
                            .text_color(color)
                            .child(gpui::StyledText::new(text).with_highlights(highlights)),
                    )
                    .into_any_element()
            }
        }
    }

    fn render_modal(&self, viewport_height: gpui::Pixels, cx: &mut Context<Self>) -> AnyElement {
        let panel = match &self.modal {
            Some(Modal::NewWorktree {
                project,
                input,
                start,
                refs,
                target,
                fetch,
                error,
                busy,
                ..
            }) => {
                let project = self.project(project);
                let name = project.map(|p| p.name.as_str()).unwrap_or_default();
                let base = project.and_then(Project::base).map(|b| git::short_ref(b));
                let branch = input.read(cx).text().trim().to_string();
                // Decided as creating it decides, so what it says is what
                // happens.
                let Refs { branches, remotes } = refs.as_ref().unwrap_or(&NO_REFS);
                let checkout =
                    (!branch.is_empty()).then(|| git::checkout(branches, remotes, &branch));
                let existing = checkout.as_ref().is_some_and(git::Checkout::exists);
                let explain = match &checkout {
                    Some(git::Checkout::Local(local)) => Some(format!(
                        "{local} already exists, so it's checked out as it is."
                    )),
                    Some(git::Checkout::Track { branch, upstream }) => Some(format!(
                        "{upstream} is checked out as a new branch {branch}, tracking it."
                    )),
                    Some(other) => other.problem(&branch),
                    None => None,
                };
                // An error needs the room more than where the folder goes.
                let target = target.clone().filter(|_| error.is_none());
                let start_value = start.read(cx).selected_value().map(String::as_str);
                let selected =
                    start_value.and_then(|value| branches.iter().find(|b| b.full == value));
                // An existing local branch is opened as it is, and there's
                // nothing to fetch without a remote.
                let opens_local = matches!(checkout, Some(git::Checkout::Local(_)));
                let no_remotes = refs.is_some() && remotes.is_empty();
                let can_fetch = !opens_local && !no_remotes;
                let fetch_label = if no_remotes {
                    "Fetch first (this repository has no remotes)".to_string()
                } else {
                    let remote = git::fetch_remote(
                        branches,
                        remotes,
                        checkout.as_ref(),
                        start_value.or(base),
                    );
                    match remote {
                        Some(remote) => {
                            format!("Fetch first, to start from the latest on {remote}")
                        }
                        None => "Fetch first, to start from the latest on the remote".into(),
                    }
                };
                let hint = (!existing)
                    .then(|| start_hint(selected, *fetch && can_fetch))
                    .flatten();
                let fetch_on = *fetch && can_fetch;
                // Typed as `origin/dev` but not in the last fetch: Create
                // asks origin before refusing the name.
                let explain = match (&checkout, fetch_on) {
                    (Some(git::Checkout::HidesRemote(remote)), true) => Some(format!(
                        "{branch} isn't in the last fetch. Create asks {remote} for it, and \
                         checks it out tracking it if it's there."
                    )),
                    _ => explain,
                };
                // While there's an error, it's what matters: first, and the
                // hint makes room for it.
                let hint = hint.filter(|_| error.is_none());
                let this = cx.entity().downgrade();
                let has_messages = hint.is_some() || explain.is_some() || error.is_some();
                div()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .gap_3()
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(format!("New worktree in {name}")),
                    )
                    .child(field_label("Branch"))
                    .child(input.clone())
                    .when_some(target, |el, target| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(theme::faint())
                                // Wrapped, not cut: the end is the part that differs.
                                .child(format!("Folder: {}", crate::paths::display(&target))),
                        )
                    })
                    .child(field_label("Start from"))
                    .child(
                        branch_dropdown(start, base.unwrap_or("The current commit").to_string())
                            .disabled(existing),
                    )
                    .child(
                        Checkbox::new("fetch-first")
                            .label(fetch_label)
                            .checked(fetch_on)
                            .disabled(!can_fetch)
                            .small()
                            .on_change(move |checked, _, cx| {
                                let checked = *checked;
                                let _ = this.update(cx, |this, cx| {
                                    if let Some(Modal::NewWorktree { fetch, error, .. }) =
                                        &mut this.modal
                                    {
                                        *fetch = checked;
                                        *error = None;
                                    }
                                    cx.notify();
                                });
                            }),
                    )
                    // The only part that scrolls, so a long error can't push
                    // the buttons out of a short window, and the dropdown
                    // above, which a scrolling box would clip, never scrolls.
                    .when(has_messages, |el| {
                        el.child(
                            div()
                                .id("new-worktree-messages")
                                .flex()
                                .flex_col()
                                .gap_2()
                                .flex_shrink(1.)
                                .min_h_0()
                                .overflow_y_scroll()
                                .when_some(error.clone(), |el, e| {
                                    el.child(div().text_color(theme::red()).child(e))
                                })
                                .when_some(hint, |el, hint| {
                                    el.child(div().text_xs().text_color(theme::faint()).child(hint))
                                })
                                .when_some(explain, |el, explain| {
                                    el.child(
                                        div().text_xs().text_color(theme::muted()).child(explain),
                                    )
                                }),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .justify_end()
                            .gap_2()
                            .child(button("cancel", "Cancel").on_click(
                                cx.listener(|this, _, window, cx| this.close_modal(window, cx)),
                            ))
                            .child(
                                button("create", if *busy { "Creating…" } else { "Create" })
                                    .bg(theme::selected())
                                    .text_color(theme::text())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.create_worktree(window, cx)
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            Some(Modal::Settings { .. }) => self.render_settings(cx),
            Some(Modal::DeleteWorktree {
                label,
                folder,
                ignored,
                stops,
                branch,
                delete_branch,
                focus,
                scroll,
                ..
            }) => {
                let on = *delete_branch;
                let this = cx.entity().downgrade();
                div()
                    .track_focus(focus)
                    // As in the system's dialogs: Return is Delete, Esc is
                    // Cancel. Space is the box, which handles its own once
                    // it's been clicked and has the keyboard.
                    .on_key_down(cx.listener(move |this, event: &gpui::KeyDownEvent, window, cx| {
                        if event.keystroke.modifiers.modified() {
                            return;
                        }
                        let own_focus = matches!(
                            &this.modal,
                            Some(Modal::DeleteWorktree { focus, .. }) if focus.is_focused(window)
                        );
                        match event.keystroke.key.as_str() {
                            // Held down since before it opened isn't an answer.
                            "enter" if !event.is_held => this.delete_confirmed(window, cx),
                            "escape" => this.close_modal(window, cx),
                            "space" if own_focus => this.set_delete_branch(!on, cx),
                            _ => return,
                        }
                        cx.stop_propagation();
                    }))
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .gap_3()
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(format!("Delete the worktree {label}?")),
                    )
                    // Scrolls, so long text can't push the buttons out of a
                    // short window.
                    .child(scrolling(
                        scroll,
                        div()
                            .id("delete-worktree-detail")
                            .track_scroll(scroll)
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .text_color(theme::muted())
                            .child("This folder and everything in it will be deleted:")
                            // On its own, and whole: it's what to check.
                            .child(code_box().child(folder.clone()))
                            .children(stops.iter().map(|stop| {
                                div().text_color(theme::yellow()).child(stop.clone())
                            }))
                            .when(!ignored.is_empty(), |el| {
                                el.child(
                                    div()
                                        .pt_1()
                                        .child("These files aren't in Git, and exist only here:"),
                                )
                                .child(names_box(ignored, 3))
                            }),
                    ))
                    .when_some(branch.as_ref(), |el, branch| {
                        let lost = lost_commits(branch).filter(|_| on);
                        let (note, color) = match (lost, &branch.in_base) {
                            (Some(lost), _) => (lost, theme::yellow()),
                            // Said before it's checked too: it's what tells
                            // a finished branch from one still needed.
                            (None, Some(base)) => (
                                format!(
                                    "Its changes are already in {base}, so nothing is lost by \
                                     deleting it."
                                ),
                                theme::green(),
                            ),
                            (None, None) if on => (
                                "Its commits are all kept elsewhere: on another branch, the remote or a tag.".into(),
                                theme::faint(),
                            ),
                            (None, None) => (
                                "The branch stays, with its commits, so you can open it again."
                                    .into(),
                                theme::faint(),
                            ),
                        };
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .flex_none()
                                .gap_1()
                                .pt_3()
                                .border_t_1()
                                .border_color(theme::border())
                                .child(
                                    Checkbox::new("delete-branch")
                                        .label(format!("Also delete the local branch {}", branch.name))
                                        .checked(on)
                                        .small()
                                        .on_change(move |checked, _, cx| {
                                            let checked = *checked;
                                            let _ = this.update(cx, |this, cx| {
                                                this.set_delete_branch(checked, cx)
                                            });
                                        }),
                                )
                                // Under the label, not the box.
                                .child(div().pl(px(22.)).text_xs().text_color(color).child(note)),
                        )
                    })
                    .child(
                        div()
                            .flex()
                            .flex_none()
                            .justify_end()
                            .gap_2()
                            .child(button("cancel", "Cancel").on_click(
                                cx.listener(|this, _, window, cx| this.close_modal(window, cx)),
                            ))
                            .child(
                                danger_button("delete", "Delete")
                                    .debug_selector(|| "delete-worktree".into())
                                    .bg(theme::selected())
                                    .text_color(theme::text())
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.delete_confirmed(window, cx)
                                    })),
                            ),
                    )
                    .into_any_element()
            }
            Some(Modal::CleanUp(clean_up)) => self.render_clean_up(clean_up, viewport_height, cx),
            Some(Modal::AddFolder(adding)) => self.render_add_folder(adding, viewport_height, cx),
            Some(Modal::GoToFile { .. } | Modal::AppSettings { .. }) | None => {
                div().into_any_element()
            }
        };

        if let Some(Modal::AppSettings { focus, row }) = &self.modal {
            return self.render_app_settings(focus, *row, cx);
        }
        // Go to File sits near the top, as in other editors, at its own
        // width.
        if let Some(Modal::GoToFile { search, .. }) = &self.modal {
            return div()
                .id("modal-backdrop")
                .absolute()
                .inset_0()
                .flex()
                .justify_center()
                .items_start()
                .pt(px(72.))
                .bg(theme::overlay())
                .occlude()
                .on_click(cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
                .child(
                    div()
                        .id("modal")
                        .occlude()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(search.clone()),
                )
                .into_any_element();
        }

        // This box doesn't scroll: a scrolling box clips what's drawn from
        // inside it, popups too, and the branch dropdown opens past the edge.
        // Dialogs that can be taller than the window scroll their middle.
        let (width, height) = match self.modal {
            Some(Modal::Settings { .. }) => (560., 760.),
            Some(Modal::CleanUp(_) | Modal::AddFolder(_)) => (620., 760.),
            _ => (520., 640.),
        };
        div()
            .id("modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::overlay())
            .occlude()
            .on_click(cx.listener(|this, _, window, cx| match this.modal {
                Some(Modal::AddFolder(_)) => this.close_add_folder(window, cx),
                _ => this.close_modal(window, cx),
            }))
            .child(
                div()
                    .id("modal")
                    .w(px(width))
                    // Within a short window too, so the buttons stay on it.
                    .max_h(px(height).min(viewport_height - px(24.)).max(px(200.)))
                    .flex()
                    .flex_col()
                    .p_5()
                    .rounded_lg()
                    .bg(theme::sidebar_bg())
                    .border_1()
                    .border_color(theme::border())
                    .shadow_lg()
                    .occlude()
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(panel),
            )
            .into_any_element()
    }
}

fn status_color(status: FileStatus) -> Hsla {
    crate::file_tree::status_color(status)
}

/// The last two parts of a path, such as `app.worktrees/feat-x`.
/// The end of a folder's path, `…/src/ui`: enough to tell apart two tabs
/// that show files with the same name. Not for naming a path in full,
/// which is `paths::display`.
#[expect(clippy::disallowed_methods, reason = "a tail, not a whole path")]
fn tab_folder_hint(path: &Path) -> String {
    let parts: Vec<_> = path.components().rev().take(2).collect();
    let tail: PathBuf = parts.into_iter().rev().collect();
    format!("…{}{}", std::path::MAIN_SEPARATOR, tail.display())
}

/// How long quitting waits for the config and what goes with it.
const QUIT_WAIT: Duration = Duration::from_secs(2);

/// What saves in the background and at quit tell each other. Held while
/// the config is being written.
#[derive(Default)]
struct Written {
    /// Goes up when a quit has saved: a save from before it does nothing.
    turn: u64,
    /// What the last save was sent and what's now on disk, until that's
    /// taken in.
    done: Option<(Config, Config)>,
    /// Projects whose ignore rules that save has yet to update.
    rules: Vec<PathBuf>,
}

/// Saves `ours`, what changed since `base`, then brings the ignore rules
/// up to date. Returns what's now on disk and what went wrong with the
/// rules, or `None` if a quit saved something newer than `turn`.
fn save_in_background(
    slot: &Mutex<Written>,
    turn: u64,
    ours: Config,
    base: &Config,
    path: &Path,
) -> anyhow::Result<Option<(Config, Vec<String>)>> {
    let lock = || slot.lock().unwrap_or_else(PoisonError::into_inner);
    let mut written = lock();
    if written.turn != turn {
        return Ok(None);
    }
    let merged = ours.save_merged(base, path, None)?;
    let projects = shared_files_changed(&ours, base);
    written.done = Some((ours, merged.clone()));
    written.rules = projects.clone();
    // Not held for the rules, which a quit needn't wait for.
    drop(written);
    let notes = update_rules(&projects, path);
    lock().rules.clear();
    Ok(Some((merged, notes)))
}

/// The projects in `ours` whose shared files aren't as in `base`.
fn shared_files_changed(ours: &Config, base: &Config) -> Vec<PathBuf> {
    ours.projects
        .iter()
        .filter(|project| {
            project.shared_files.as_slice()
                != base
                    .project(&project.path)
                    .map_or(&[][..], |prior| prior.shared_files.as_slice())
        })
        .map(|project| project.path.clone())
        .collect()
}

/// Brings the projects' ignore rules in line with the config saved at
/// `path`, and returns what went wrong.
fn update_rules(projects: &[PathBuf], path: &Path) -> Vec<String> {
    projects
        .iter()
        .filter_map(|project| {
            shared_files::sync_exclude(project, path)
                .err()
                .map(|error| format!("{error:#}"))
        })
        .collect()
}

/// As [`shortcut`], for the few that are plain Ctrl off macOS.
fn shortcut_plain(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+{key}")
    }
}

/// How a shortcut reads on this platform, such as ⌘T or Ctrl+Shift+T.
pub fn shortcut(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌘{key}")
    } else {
        format!("Ctrl+Shift+{key}")
    }
}

/// A shortcut with Shift as well. Elsewhere than macOS, shortcuts already
/// use Shift.
pub fn shortcut_shift(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⇧⌘{key}")
    } else {
        format!("Ctrl+Shift+{key}")
    }
}

#[path = "workspace_restore.rs"]
mod restore;

#[path = "workspace_agents.rs"]
mod agent_watch;

#[path = "workspace_scm.rs"]
mod scm_panel;

#[path = "workspace_cleanup.rs"]
mod clean_up;

#[path = "workspace_folders.rs"]
mod folders;

#[path = "workspace_appearance.rs"]
mod appearance;

#[path = "workspace_tabs.rs"]
mod tabs;

#[path = "workspace_split.rs"]
mod split;

#[path = "workspace_avatars.rs"]
mod project_avatars;

#[path = "workspace_settings.rs"]
mod settings;

#[path = "workspace_rename.rs"]
mod rename;

#[path = "workspace_starred.rs"]
mod starred;

#[path = "workspace_sticky.rs"]
mod sticky;

#[path = "workspace_welcome.rs"]
mod welcome;

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
