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

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures::StreamExt as _;

use gpui::{
    AnyElement, App, AppContext as _, ClickEvent, Context, CursorStyle, DragMoveEvent, Entity,
    FocusHandle, Focusable, Hsla, ListHorizontalSizingBehavior, MouseButton, PathPromptOptions,
    PromptLevel, ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, Window,
    actions, div, prelude::*, px, uniform_list,
};
use gpui_component::Sizable as _;
use gpui_component::button::{Button, ButtonVariants as _};
use gpui_component::menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem};
use gpui_component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_component::select::{Select, SelectEvent, SelectState};

use crate::change_tree::{self, ChangeRow};
use crate::config::{Config, Panel, ProjectConfig, Sidebar};
use crate::diff::{self, FileDiff, FileStatus, LineKind};
use crate::editor::{Disk, EditorEvent, FileEditor};
use crate::file_icons;
use crate::file_tree::{FileTree, TreeEvent, tree_chevron, tree_row};
use crate::git::{self, WorktreeEntry};
use crate::highlight::{self, FileColors};
use crate::icons::Icon;
use crate::refresh::{self, Job};
use crate::shared_files::{self, ShareMode, SharedFile};
use crate::terminal::{self, TerminalEvent, TerminalView};
use crate::text_input::{TextInput, TextInputEvent};
use crate::theme;
use crate::truncated;
use crate::watch::{self, Change, FileWatcher, Places, WatchEvent};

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
        NextWorktree,
        PreviousWorktree,
        ShowChanges,
        ShowFiles,
        Refresh,
        ToggleLeftSidebar,
        ToggleRightSidebar,
    ]
);

/// Shows the tab at this position, from 0. Past the end means the last one,
/// so Cmd-9 always shows the last tab, as in other editors.
#[derive(Clone, PartialEq, gpui::Action)]
#[action(namespace = heatblast, no_json)]
pub struct ActivateTab(pub usize);

/// The centre never gets narrower than this when a sidebar is dragged.
const CENTRE_MIN_WIDTH: f32 = 320.;

/// Everything is re-read this often, in case the file watcher missed
/// something. Normally changes arrive within a fraction of a second.
const POLL_EVERY: Duration = Duration::from_secs(30);
/// File events are gathered until none arrive for this long...
const SETTLE: Duration = Duration::from_millis(200);
/// ...but no longer than this, so a constant stream still shows up.
const SETTLE_AT_MOST: Duration = Duration::from_secs(1);

struct Project {
    root: PathBuf,
    name: SharedString,
    expanded: bool,
    base: Option<String>,
    /// The commit `base` pointed at, to notice it moving.
    base_commit: Option<String>,
    /// The shared `.git` folder, watched for Git's own changes.
    git_dir: Option<PathBuf>,
    worktrees: Vec<Worktree>,
    error: Option<SharedString>,
    loaded: bool,
}

struct Worktree {
    entry: WorktreeEntry,
    /// Files changed since the base branch, if Git could tell.
    files: Option<Arc<BTreeMap<PathBuf, FileStatus>>>,
}

impl Worktree {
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
    /// Everything changed since the base branch. At most one per worktree.
    Changes,
}

impl Item {
    fn focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        match self {
            Item::Terminal { view, .. } => Some(view.read(cx).focus_handle(cx)),
            Item::Editor(editor) => Some(editor.read(cx).focus_handle(cx)),
            Item::Changes => None,
        }
    }
}

struct Session {
    items: Vec<Item>,
    /// The tab shown, an index into `items` while there are any.
    active: usize,
    terminals_opened: usize,
    tab_scroll: gpui::ScrollHandle,
    /// When you last looked at this worktree, for the "needs you" dot.
    seen_at: Instant,
    bell: bool,
    diff: DiffState,
    /// Made when the worktree is first shown with the files panel open.
    tree: Option<(Entity<FileTree>, Subscription)>,
}

impl Session {
    fn new() -> Self {
        Self {
            items: Vec::new(),
            active: 0,
            terminals_opened: 0,
            tab_scroll: gpui::ScrollHandle::new(),
            seen_at: Instant::now(),
            bell: false,
            diff: DiffState::default(),
            tree: None,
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

    fn active_item(&self) -> Option<&Item> {
        self.items.get(self.active)
    }

    fn showing_changes(&self) -> bool {
        matches!(self.active_item(), Some(Item::Changes))
    }

    /// Where a new tab goes: after the one shown, as in other editors.
    fn insert(&mut self, item: Item) -> usize {
        let ix = if self.items.is_empty() {
            0
        } else {
            self.active + 1
        };
        self.items.insert(ix, item);
        self.active = ix;
        ix
    }

    /// Moves the tab at `from` to `to`, keeping the shown tab shown.
    fn move_item(&mut self, from: usize, to: usize) {
        if from >= self.items.len() || to >= self.items.len() || from == to {
            return;
        }
        let shown = self.active;
        let item = self.items.remove(from);
        self.items.insert(to, item);
        self.active = if shown == from {
            to
        } else if from < shown && to >= shown {
            shown - 1
        } else if from > shown && to <= shown {
            shown + 1
        } else {
            shown
        };
    }

    /// Takes a tab away; the one to its right is shown next, or the new last.
    fn remove(&mut self, ix: usize) -> Option<Item> {
        if ix >= self.items.len() {
            return None;
        }
        let item = self.items.remove(ix);
        if ix < self.active || self.active >= self.items.len() {
            self.active = self.active.saturating_sub(1);
        }
        Some(item)
    }

    fn dirty_editors(&self, cx: &App) -> Vec<Entity<FileEditor>> {
        self.editors()
            .filter(|e| e.read(cx).is_dirty())
            .cloned()
            .collect()
    }
}

/// A tab being dragged to a new place.
#[derive(Clone)]
struct DraggedTab {
    worktree: PathBuf,
    ix: usize,
    title: SharedString,
}

impl Render for DraggedTab {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_1()
            .rounded_md()
            .bg(theme::selected())
            .text_color(theme::text())
            .text_sm()
            .child(self.title.clone())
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

#[derive(Default)]
struct DiffState {
    files: Arc<Vec<FileDiff>>,
    /// Syntax colours, which arrive after the diff itself.
    colors: Arc<diff::DiffColors>,
    /// Which load `files` came from, so colours for an older one are dropped.
    generation: u64,
    /// Each file's syntax colours by blob id, so reloads only highlight what
    /// changed.
    color_cache: Arc<Mutex<HashMap<String, Arc<FileColors>>>>,
    rows: Rc<Vec<Row>>,
    /// The row where each file starts, for jumping to it.
    file_rows: Vec<usize>,
    loaded: bool,
    loading: bool,
    error: Option<SharedString>,
    scroll: UniformListScrollHandle,
    files_scroll: UniformListScrollHandle,
    base: Option<String>,
    /// Something changed while loading, so load again when done.
    stale: bool,
    /// Big files the person asked to see.
    expanded: HashSet<String>,
    /// The CHANGES tree's rows, rebuilt when the files or `collapsed` change.
    tree: Rc<Vec<ChangeRow>>,
    /// Folders closed in the CHANGES tree, kept across reloads.
    collapsed: HashSet<String>,
    /// A file to scroll to once the diff has loaded.
    reveal: Option<String>,
}

/// One line of the diff view. Rows point into `DiffState::files` rather than
/// copying it, as a big diff has hundreds of thousands of them.
enum Row {
    File(usize),
    /// Why a file's lines aren't shown: binary, too large, or collapsed.
    Note(usize),
    Hunk(usize, usize),
    Line(usize, usize, usize),
    /// How many lines past the limit a file shown on request has.
    Hidden(usize),
}

#[derive(Clone, Copy, PartialEq, Eq)]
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
        /// The project's branches, to tell a new branch from an existing
        /// one; empty until loaded.
        branches: Vec<git::Branch>,
        error: Option<SharedString>,
        busy: bool,
    },
    Settings {
        project: PathBuf,
        input: Entity<TextInput>,
        base_input: Entity<TextInput>,
        mode: ShareMode,
        error: Option<SharedString>,
        note: Option<SharedString>,
        /// A file that is no longer shared but still linked in these
        /// worktrees, with the offer to remove the links.
        unlink: Option<(String, Vec<PathBuf>)>,
    },
}

struct Notice {
    text: SharedString,
    is_error: bool,
}

pub struct Workspace {
    config_path: PathBuf,
    config: Config,
    /// Set when the config file couldn't be read, so it is never overwritten.
    config_broken: bool,
    /// The config as last read or saved, to merge with another copy's.
    config_base: Config,
    projects: Vec<Project>,
    selected: Option<PathBuf>,
    sessions: HashMap<PathBuf, Session>,
    pushing: HashSet<PathBuf>,
    /// Where new worktrees go: `~/heatblast/workspaces`.
    worktrees_home: PathBuf,
    /// Labels cut off when last drawn, to give them a tooltip.
    cut_labels: truncated::Cut,
    /// The worktree whose options menu is open, so its button stays shown.
    worktree_menu: Option<PathBuf>,
    modal: Option<Modal>,
    notice: Option<Notice>,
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
    places: Places,
    watcher: FileWatcher,
    watch_failed: bool,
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
                }),
            ),
            Ok(config) => (config, false, None),
            Err(error) => (
                Config::default(),
                true,
                Some(Notice {
                    text: format!("{error:#}").into(),
                    is_error: true,
                }),
            ),
        };
        let projects = config
            .projects
            .iter()
            .map(|p| Project::new(p.path.clone()))
            .collect();

        // One timer keeps the status dots current and re-reads everything now
        // and then.
        let ticker = cx.spawn(async move |this, cx| {
            let mut last_poll = Instant::now();
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let poll = last_poll.elapsed() >= POLL_EVERY;
                if poll {
                    last_poll = Instant::now();
                }
                let alive = this.update(cx, |this, cx| {
                    if poll {
                        this.refresh_all(cx);
                    }
                    cx.notify();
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
        window.on_window_should_close(cx, move |window, cx| {
            this.update(cx, |this, cx| this.confirm_quit(window, cx))
                .unwrap_or(true)
        });

        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        // Tests make worktrees beside their own config, never in ~.
        let worktrees_home = if cfg!(test) {
            config_path.with_file_name("worktrees")
        } else {
            git::worktrees_home()
        };
        let mut workspace = Self {
            config_path,
            config_base: config.clone(),
            config,
            config_broken,
            projects,
            selected: None,
            sessions: HashMap::new(),
            pushing: HashSet::new(),
            worktrees_home,
            worktree_menu: None,
            cut_labels: Default::default(),
            modal: None,
            notice,
            focus_handle,
            quit_confirmed: false,
            queue: refresh::Queue::new(refresh::default_limit()),
            triggers: HashMap::new(),
            ignored_dirs: HashMap::new(),
            places: Places::default(),
            watcher,
            watch_failed: false,
            #[cfg(test)]
            worktree_loads: 0,
            _ticker: ticker,
            _watching: watching,
        };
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
        workspace.refresh_all(cx);
        workspace
    }

    // ---------- Projects ----------

    fn save_config(&mut self) {
        if self.config_broken {
            return;
        }
        match self
            .config
            .save_merged(&self.config_base, &self.config_path)
        {
            Ok(merged) => {
                self.config_base = merged.clone();
                self.config = merged;
            }
            Err(error) => self.show_error(format!("Couldn't save settings: {error:#}")),
        }
    }

    fn add_project(&mut self, _: &AddProject, _window: &mut Window, cx: &mut Context<Self>) {
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: true,
            prompt: Some("Add".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else {
                return;
            };
            for path in paths {
                let root = cx
                    .background_spawn(async move { git::main_worktree(&path) })
                    .await;
                let _ = this.update(cx, |this, cx| match root {
                    Ok(root) => this.insert_project(root, cx),
                    Err(error) => {
                        this.show_error(format!("{error:#}"));
                        cx.notify();
                    }
                });
            }
        })
        .detach();
    }

    fn insert_project(&mut self, root: PathBuf, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.iter_mut().find(|p| p.root == root) {
            project.expanded = true;
        } else {
            // Another copy of Heatblast may have added it already.
            if self.config.project(&root).is_none() {
                self.config.projects.push(ProjectConfig::new(root.clone()));
            }
            self.projects.push(Project::new(root.clone()));
            self.save_config();
        }
        self.refresh_project(&root, cx);
        cx.notify();
    }

    fn remove_project(&mut self, root: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let running = self.running_in(|path| self.project_of(path) == Some(root));
        let detail = if running > 0 {
            format!(
                "Its files stay on disk. {} that are still running will be stopped.",
                plural(running, "terminal")
            )
        } else {
            "Its files stay on disk. You can add it again any time.".into()
        };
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
                let worktrees: Vec<PathBuf> = this
                    .project(&root)
                    .map(|p| p.worktrees.iter().map(|w| w.entry.path.clone()).collect())
                    .unwrap_or_default();
                for path in &worktrees {
                    this.sessions.remove(path);
                }
                if this
                    .selected
                    .as_ref()
                    .is_some_and(|s| worktrees.contains(s))
                {
                    this.selected = None;
                }
                this.projects.retain(|p| p.root != root);
                this.config.projects.retain(|p| p.path != root);
                this.modal = None;
                this.save_config();
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- Sidebars ----------

    fn toggle_sidebar(&mut self, edge: Edge, window: &mut Window, cx: &mut Context<Self>) {
        let layout = &mut self.config.layout;
        match edge {
            Edge::Left => layout.left.open = !layout.left.open,
            Edge::Right => layout.right.open = !layout.right.open,
        }
        self.save_config();
        self.right_panel_shown(window, cx);
        cx.notify();
    }

    /// Shows `panel` in the right sidebar, opening it if it's closed.
    fn show_panel(&mut self, panel: Panel, window: &mut Window, cx: &mut Context<Self>) {
        let layout = &mut self.config.layout;
        if layout.right.open && layout.panel == panel {
            return;
        }
        layout.right.open = true;
        layout.panel = panel;
        self.save_config();
        self.right_panel_shown(window, cx);
        cx.notify();
    }

    /// The right sidebar may now show something it didn't: load it.
    fn right_panel_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.selected.clone() else {
            return;
        };
        self.ensure_tree(&path, window, cx);
        // Always read it again: while it was hidden, nothing kept it current.
        if self.changes_panel_open() {
            self.load_diff(&path, cx);
        }
    }

    fn changes_panel_open(&self) -> bool {
        let layout = self.config.layout;
        layout.right.open && layout.panel == Panel::Changes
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
        let layout = &mut self.config.layout;
        let (sidebar, other, wanted) = match event.drag(cx).0 {
            Edge::Left => (&mut layout.left, layout.right, x),
            Edge::Right => (&mut layout.right, layout.left, viewport - x),
        };
        let width = sidebar_width(wanted, viewport, other.open.then_some(other.width));
        if sidebar.width != width {
            sidebar.width = width;
            cx.notify();
        }
    }

    /// The selected worktree's file tree, made the first time it's needed.
    fn ensure_tree(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let layout = self.config.layout;
        if !layout.right.open || layout.panel != Panel::Files {
            return;
        }
        let statuses = self
            .worktree(path)
            .and_then(|w| w.files.clone())
            .unwrap_or_default();
        let Some(session) = self.sessions.get_mut(path) else {
            return;
        };
        if session.tree.is_some() {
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
                    TreeEvent::Open(file) => this.open_file(&worktree, file, window, cx),
                    TreeEvent::Failed(error) => this.show_error(error.clone()),
                },
            );
        session.tree = Some((tree, subscription));
    }

    /// Shows the Changes tab, opening it if need be, scrolled to `file`.
    fn open_changes(
        &mut self,
        worktree: &Path,
        file: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.diff_on_screen(worktree);
        let session = self
            .sessions
            .entry(worktree.to_path_buf())
            .or_insert_with(Session::new);
        if file.is_some() {
            session.diff.reveal = file;
        }
        let ix = match session
            .items
            .iter()
            .position(|i| matches!(i, Item::Changes))
        {
            Some(ix) => {
                session.active = ix;
                ix
            }
            None => session.insert(Item::Changes),
        };
        session.tab_scroll.scroll_to_item(ix);
        let loaded = session.diff.loaded;
        window.focus(&self.focus_handle, cx);
        if current && loaded {
            self.reveal_in_diff(worktree);
        } else {
            self.load_diff(worktree, cx);
        }
        cx.notify();
    }

    fn reveal_in_diff(&mut self, worktree: &Path) {
        let Some(diff) = self.sessions.get_mut(worktree).map(|s| &mut s.diff) else {
            return;
        };
        if !diff.loaded {
            return;
        }
        let Some(file) = diff.reveal.take() else {
            return;
        };
        if let Some(ix) = diff.files.iter().position(|f| f.path == file) {
            // Open the folders it's in, so it has a row to scroll to.
            if change_tree::ancestors(&file).any(|folder| diff.collapsed.remove(folder)) {
                diff.tree = Rc::new(change_tree::rows(&diff.files, &diff.collapsed));
            }
            let tree_row = diff
                .tree
                .iter()
                .position(|row| matches!(row, ChangeRow::File { file, .. } if *file == ix));
            if let Some(tree_row) = tree_row {
                diff.files_scroll
                    .scroll_to_item(tree_row, ScrollStrategy::Nearest);
            }
            if let Some(&row) = diff.file_rows.get(ix) {
                diff.scroll.scroll_to_item_strict(row, ScrollStrategy::Top);
            }
        }
    }

    // ---------- Refreshing ----------

    /// Re-reads every project's worktrees and every worktree's changes.
    fn refresh_all(&mut self, cx: &mut Context<Self>) {
        for project in &self.projects {
            self.queue.request(Job::Project(project.root.clone()));
            for worktree in &project.worktrees {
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
        let base_override = self
            .config
            .project(&root)
            .and_then(|p| p.base_branch.clone());
        cx.spawn(async move |this, cx| {
            let task_root = root.clone();
            let result = cx
                .background_spawn(async move { load_project(&task_root, base_override) })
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
        let base = self
            .project_of(&path)
            .and_then(|root| self.project(root))
            .and_then(|p| p.base.clone());
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let result = cx
                .background_spawn(async move { load_worktree(&task_path, base, trigger) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.queue.finished(&job);
                this.apply_worktree(&path, result, cx);
                this.run_jobs(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn apply_project(
        &mut self,
        root: &Path,
        result: anyhow::Result<ProjectState>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.projects.iter_mut().find(|p| p.root == root) else {
            return;
        };
        project.loaded = true;
        let state = match result {
            Ok(state) => state,
            Err(error) => {
                project.error = Some(format!("{error:#}").into());
                return;
            }
        };
        project.error = None;
        let base_moved = project.base != state.base || project.base_commit != state.base_commit;
        let mut old: HashMap<PathBuf, Worktree> = project
            .worktrees
            .drain(..)
            .map(|w| (w.entry.path.clone(), w))
            .collect();
        let mut stale = Vec::new();
        for entry in state.worktrees {
            let previous = old.remove(&entry.path);
            // Only worktrees whose commit or branch moved need Git again, or
            // all of them when the base moved, since what they're compared
            // against did.
            let unchanged = previous.as_ref().is_some_and(|w| {
                w.files.is_some() && w.entry.head == entry.head && w.entry.branch == entry.branch
            });
            if (base_moved || !unchanged) && !entry.prunable {
                stale.push(entry.path.clone());
            }
            project.worktrees.push(Worktree {
                files: previous.and_then(|w| w.files),
                entry,
            });
        }
        project.base = state.base;
        project.base_commit = state.base_commit;
        project.git_dir = state.git_dir;
        for gone in old.into_keys() {
            self.queue.cancel(&Job::Worktree(gone.clone()));
            self.triggers.remove(&gone);
            self.ignored_dirs.remove(&gone);
        }
        for path in stale {
            self.refresh_worktree(path, None);
        }
        self.watch_worktrees();
        cx.notify();
    }

    fn apply_worktree(&mut self, path: &Path, result: WorktreeState, cx: &mut Context<Self>) {
        self.ignored_dirs
            .entry(path.to_path_buf())
            .or_default()
            .extend(result.ignored_dirs);
        let Some(files) = result.files else {
            return;
        };
        #[cfg(test)]
        {
            self.worktree_loads += 1;
        }
        let Some(worktree) = self
            .projects
            .iter_mut()
            .flat_map(|p| &mut p.worktrees)
            .find(|w| w.entry.path == path)
        else {
            return;
        };
        let files = files.ok().map(Arc::new);
        worktree.files = files;
        let statuses = worktree.files.clone().unwrap_or_default();
        if let Some((tree, _)) = self.sessions.get(path).and_then(|s| s.tree.as_ref()) {
            tree.update(cx, |tree, cx| tree.set_statuses(statuses, cx));
        }
        // Keep an open diff current while agents work. Git re-read this
        // worktree because something that matters moved: a file that isn't
        // ignored, its commit, or the base it's compared with.
        if self.diff_on_screen(path) {
            self.load_diff(path, cx);
        }
    }

    /// Watches every worktree folder, and each `.git` folder that isn't
    /// inside one.
    fn watch_worktrees(&mut self) {
        let mut places = Places::default();
        let mut folders = BTreeSet::new();
        for project in &self.projects {
            for worktree in &project.worktrees {
                if !worktree.entry.prunable {
                    places.add_worktree(&worktree.entry.path);
                    folders.insert(worktree.entry.path.clone());
                }
            }
            if let Some(git_dir) = &project.git_dir {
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

    /// Without a watcher, changes still show up, through the slow poll.
    fn watch_failed(&mut self, error: &notify::Error) {
        if !self.watch_failed {
            self.watch_failed = true;
            self.show_error(format!(
                "Heatblast can't watch these folders for changes ({error}), so it will \
                 check every {} seconds instead.",
                POLL_EVERY.as_secs()
            ));
        }
    }

    /// Turns a batch of file events into refreshes.
    fn files_changed(&mut self, batch: Vec<WatchEvent>, cx: &mut Context<Self>) {
        let mut changed: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
        let mut git_changed = HashSet::new();
        for event in batch {
            let paths = match event {
                WatchEvent::Paths(paths) => paths,
                WatchEvent::Rescan => {
                    self.ignored_dirs.clear();
                    for (tree, _) in self.sessions.values().filter_map(|s| s.tree.as_ref()) {
                        tree.update(cx, |tree, cx| tree.reload_all(cx));
                    }
                    self.refresh_all(cx);
                    return;
                }
            };
            for path in paths {
                match self.places.classify(&path) {
                    Some(Change::File { worktree, relative }) => {
                        changed.entry(worktree).or_default().push(relative)
                    }
                    Some(Change::Git { project }) => {
                        git_changed.insert(project);
                    }
                    None => {}
                }
            }
        }
        for project in git_changed {
            // Ignore rules may live in `info/exclude`, so forget them.
            if let Some(p) = self.projects.iter().find(|p| p.root == project) {
                for worktree in &p.worktrees {
                    self.ignored_dirs.remove(&worktree.entry.path);
                    if let Some((tree, _)) = self
                        .sessions
                        .get(&worktree.entry.path)
                        .and_then(|s| s.tree.as_ref())
                    {
                        tree.update(cx, |tree, cx| tree.reload_all(cx));
                    }
                }
            }
            self.queue.request(Job::Project(project));
        }
        self.files_changed_under_editors(&changed, cx);
        for (worktree, mut paths) in changed {
            // The tree shows ignored files too, so it hears of every change.
            if let Some((tree, _)) = self.sessions.get(&worktree).and_then(|s| s.tree.as_ref()) {
                tree.update(cx, |tree, cx| tree.files_changed(&paths, cx));
            }
            if paths
                .iter()
                .any(|p| p.file_name().is_some_and(|name| name == ".gitignore"))
            {
                self.ignored_dirs.remove(&worktree);
                self.refresh_worktree(worktree, None);
                continue;
            }
            if let Some(ignored) = self.ignored_dirs.get(&worktree) {
                paths.retain(|path| {
                    !ignored.contains(path) && !watch::ancestors(path).any(|a| ignored.contains(a))
                });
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
        let session = self
            .sessions
            .entry(path.clone())
            .or_insert_with(Session::new);
        session.seen_at = Instant::now();
        session.bell = false;
        let focus = session.active_item().and_then(|item| item.focus_handle(cx));
        self.selected = Some(path.clone());
        self.ensure_tree(&path, window, cx);
        window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        if self.diff_on_screen(&path) {
            self.load_diff(&path, cx);
        }
        cx.notify();
    }

    fn visible_worktrees(&self) -> Vec<PathBuf> {
        self.projects
            .iter()
            .filter(|p| p.expanded)
            .flat_map(|p| p.worktrees.iter().map(|w| w.entry.path.clone()))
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
                if let Some(Modal::NewWorktree { error, .. }) = &mut this.modal {
                    *error = None;
                }
                cx.notify();
            }
        })
        .detach();
        let start = cx.new(|cx| {
            SelectState::new(SearchableVec::new(Vec::new()), None, window, cx).searchable(true)
        });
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
        let base = self.project(&project).and_then(|p| p.base.clone());
        let root = project.clone();
        let field = start.clone();
        cx.spawn_in(window, async move |this, cx| {
            let task_root = root.clone();
            let result = cx
                .background_spawn(async move { git::branches(&task_root) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(list) => {
                    let Some(Modal::NewWorktree {
                        project, branches, ..
                    }) = &mut this.modal
                    else {
                        return;
                    };
                    if *project != root {
                        return;
                    }
                    *branches = list.clone();
                    field.update(cx, |field, cx| {
                        field.set_items(SearchableVec::new(list), window, cx);
                        if let Some(base) = &base {
                            field.set_selected_value(base, window, cx);
                        }
                    });
                    cx.notify();
                }
                // The base branch is still used without the list.
                Err(error) => log::warn!("couldn't list branches: {error:#}"),
            });
        })
        .detach();

        self.modal = Some(Modal::NewWorktree {
            project,
            input,
            start,
            branches: Vec::new(),
            error: None,
            busy: false,
        });
        cx.notify();
    }

    fn create_worktree(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::NewWorktree {
            project,
            input,
            start,
            busy,
            error,
            ..
        }) = &mut self.modal
        else {
            return;
        };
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
        let start = start.or_else(|| self.project(&root).and_then(|p| p.base.clone()));
        let shared = self
            .config
            .project(&root)
            .map(|p| p.shared_files.clone())
            .unwrap_or_default();
        cx.notify();

        cx.spawn_in(window, async move |this, cx| {
            let task_root = root.clone();
            let result = cx
                .background_spawn(async move {
                    let root = task_root;
                    git::check_branch_name(&root, &branch)?;
                    let path = git::default_worktree_path(&home, &root, &branch);
                    git::add_worktree(&root, &path, &branch, start.as_deref())?;
                    let path = git::listed_path(&root, &path);
                    let mut note = None;
                    if !shared.is_empty() {
                        if let Err(error) = shared_files::update_exclude(&root, &shared) {
                            note = Some(format!("Couldn't update .git/info/exclude: {error:#}"));
                        }
                        let results = shared_files::apply(&root, &path, &shared);
                        note = note.or(shared_files::summarize(&results));
                    }
                    anyhow::Ok((path, note))
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok((path, note)) => {
                    this.modal = None;
                    if let Some(note) = note {
                        this.show_error(note);
                    }
                    this.refresh_project(&root, cx);
                    this.select(path.clone(), window, cx);
                    this.open_terminal(&path, window, cx);
                }
                Err(error) => {
                    if let Some(Modal::NewWorktree {
                        error: slot, busy, ..
                    }) = &mut this.modal
                    {
                        *slot = Some(format!("{error:#}").into());
                        *busy = false;
                    }
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn remove_worktree(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(root) = self.project_of(&path).map(Path::to_path_buf) else {
            return;
        };
        let label = self.worktree_label(&path);
        let running = self.running_in(|p| p == path);
        let mut detail = format!(
            "This deletes its folder, {}, and the files in it. The branch {label} stays, \
             with its commits, so you can open it again.",
            crate::paths::display(&path)
        );
        if running > 0 {
            detail.push_str(&format!(
                " {} still running will be stopped.",
                plural(running, "terminal")
            ));
        }
        let unsaved = self
            .sessions
            .get(&path)
            .map(|s| s.dirty_editors(cx).len())
            .unwrap_or(0);
        if unsaved > 0 {
            detail.push_str(&format!(
                " {} with unsaved changes will be closed without saving.",
                plural(unsaved, "file")
            ));
        }
        let answer = window.prompt(
            PromptLevel::Warning,
            &format!("Delete the worktree {label}?"),
            Some(&detail),
            &["Delete", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let mut force = false;
            loop {
                // Stop its terminals first, so nothing is writing in the folder.
                let _ = this.update(cx, |this, cx| {
                    this.sessions.remove(&path);
                    cx.notify();
                });
                let (task_root, task_path) = (root.clone(), path.clone());
                let result = cx
                    .background_spawn(
                        async move { git::remove_worktree(&task_root, &task_path, force) },
                    )
                    .await;
                match result {
                    Ok(()) => break,
                    Err(error) if !force && is_dirty_error(&error) => {
                        let Ok(answer) = this.update_in(cx, |_, window, cx| {
                            window.prompt(
                                PromptLevel::Critical,
                                &format!("{label} has changes that aren't committed"),
                                Some("Deleting it anyway loses those changes for good."),
                                &["Delete Anyway", "Cancel"],
                                cx,
                            )
                        }) else {
                            return;
                        };
                        if answer.await != Ok(0) {
                            return;
                        }
                        force = true;
                    }
                    Err(error) => {
                        let _ = this.update(cx, |this, cx| {
                            this.show_error(format!("Couldn't delete {label}: {error:#}"));
                            cx.notify();
                        });
                        return;
                    }
                }
            }
            let _ = this.update(cx, |this, cx| {
                if this.selected.as_ref() == Some(&path) {
                    this.selected = None;
                }
                this.refresh_project(&root, cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn push(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        if !self.pushing.insert(path.clone()) {
            return;
        }
        let label = self.worktree_label(&path);
        self.notice = Some(Notice {
            text: format!("Pushing {label}…").into(),
            is_error: false,
        });
        cx.notify();
        cx.spawn(async move |this, cx| {
            let task_path = path.clone();
            let result = cx
                .background_spawn(async move { git::push(&task_path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.pushing.remove(&path);
                this.notice = Some(match result {
                    Ok(_) => Notice {
                        text: format!("Pushed {label} to origin.").into(),
                        is_error: false,
                    },
                    Err(error) => Notice {
                        text: format!("Couldn't push {label}: {error:#}").into(),
                        is_error: true,
                    },
                });
                cx.notify();
            });
        })
        .detach();
    }

    // ---------- Terminals ----------

    fn open_terminal(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let spawned = match terminal::spawn(path) {
            Ok(spawned) => spawned,
            Err(error) => {
                self.show_error(format!("Couldn't start a terminal: {error:#}"));
                cx.notify();
                return;
            }
        };
        let view = cx.new(|cx| TerminalView::new(spawned, window, cx));
        cx.subscribe_in(&view, window, |this, view, event, window, cx| match event {
            TerminalEvent::Exited => {
                let view = view.clone();
                this.remove_item_where(
                    move |item| matches!(item, Item::Terminal { view: v, .. } if *v == view),
                    window,
                    cx,
                )
            }
            TerminalEvent::Bell => {
                if let Some(session) = this.session_of(view) {
                    session.bell = true;
                }
                cx.notify();
            }
        })
        .detach();
        let focus = view.read(cx).focus_handle(cx);
        let session = self
            .sessions
            .entry(path.to_path_buf())
            .or_insert_with(Session::new);
        session.terminals_opened += 1;
        let number = session.terminals_opened;
        let ix = session.insert(Item::Terminal { view, number });
        session.tab_scroll.scroll_to_item(ix);
        window.focus(&focus, cx);
        cx.notify();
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
        session.tab_scroll.scroll_to_item(ix);
        window.focus(&focus, cx);
        cx.notify();
    }

    fn session_of(&mut self, view: &Entity<TerminalView>) -> Option<&mut Session> {
        self.sessions
            .values_mut()
            .find(|s| s.terminals().any(|t| t == view))
    }

    /// Shows a tab, and focuses what's in it.
    fn activate(
        &mut self,
        worktree: &Path,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.diff_on_screen(worktree);
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let Some(item) = session.items.get(ix) else {
            return;
        };
        session.active = ix;
        session.tab_scroll.scroll_to_item(ix);
        let changes = matches!(item, Item::Changes);
        let focus = item.focus_handle(cx);
        window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        if changes && !current {
            self.load_diff(worktree, cx);
        }
        cx.notify();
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

    /// Takes away the first tab of any worktree that matches. Dropping a
    /// terminal's view stops its PTY thread, which hangs up on the shell.
    fn remove_item_where(
        &mut self,
        matches: impl Fn(&Item) -> bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((path, ix)) = self.sessions.iter().find_map(|(path, session)| {
            session
                .items
                .iter()
                .position(&matches)
                .map(|ix| (path.clone(), ix))
        }) else {
            return;
        };
        let Some(session) = self.sessions.get_mut(&path) else {
            return;
        };
        session.remove(ix);
        if self.selected.as_ref() == Some(&path) {
            let focus = session.active_item().and_then(|item| item.focus_handle(cx));
            window.focus(&focus.unwrap_or_else(|| self.focus_handle.clone()), cx);
        }
        cx.notify();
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
        match item {
            Item::Changes => {
                self.remove_item_where(|item| matches!(item, Item::Changes), window, cx);
            }
            Item::Terminal { view, .. } => {
                let same = {
                    let view = view.clone();
                    move |item: &Item| matches!(item, Item::Terminal { view: v, .. } if *v == view)
                };
                if !view.read(cx).has_running_process() {
                    self.remove_item_where(same, window, cx);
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
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.remove_item_where(same, window, cx)
                        });
                    }
                })
                .detach();
            }
            Item::Editor(editor) => {
                let same = {
                    let editor = editor.clone();
                    move |item: &Item| matches!(item, Item::Editor(e) if *e == editor)
                };
                if !editor.read(cx).is_dirty() {
                    self.remove_item_where(same, window, cx);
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
                    let close = match answer.await {
                        Ok(0) => editor.update(cx, |editor, cx| editor.save(cx)),
                        Ok(1) => true,
                        _ => false,
                    };
                    if close {
                        let _ = this.update_in(cx, |this, window, cx| {
                            this.remove_item_where(same, window, cx)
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

    /// Puts a dragged tab where it was dropped.
    fn drop_tab(&mut self, dragged: &DraggedTab, onto: usize, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get_mut(&dragged.worktree) {
            session.move_item(dragged.ix, onto);
            cx.notify();
        }
    }

    fn running_in(&self, include: impl Fn(&Path) -> bool) -> usize {
        // Reading entities needs `App`, which isn't available here, so this
        // counts terminals; `confirm_quit` checks processes itself.
        self.sessions
            .iter()
            .filter(|(path, _)| include(path))
            .map(|(_, s)| s.terminals().count())
            .sum()
    }

    /// Asks before quitting while agents are still running or files have
    /// edits that aren't saved.
    fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.quit_confirmed {
            return true;
        }
        let busy = self
            .sessions
            .values()
            .flat_map(Session::terminals)
            .filter(|t| t.read(cx).has_running_process())
            .count();
        let dirty: Vec<_> = self
            .sessions
            .values()
            .flat_map(|s| s.dirty_editors(cx))
            .collect();
        if busy == 0 && dirty.is_empty() {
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
            let quit = match answer.await {
                Ok(0) if !dirty.is_empty() => {
                    let mut saved = true;
                    for editor in &dirty {
                        saved &= editor.update(cx, |editor, cx| editor.save(cx));
                    }
                    saved
                }
                Ok(0) => true,
                Ok(1) => !dirty.is_empty(),
                _ => false,
            };
            if quit {
                let _ = this.update(cx, |this, cx| {
                    this.quit_confirmed = true;
                    cx.quit();
                });
            }
        })
        .detach();
        false
    }

    // ---------- Changes ----------

    fn load_diff(&mut self, path: &Path, cx: &mut Context<Self>) {
        let base = self
            .project_of(path)
            .and_then(|root| self.project(root))
            .and_then(|p| p.base.clone());
        let session = self
            .sessions
            .entry(path.to_path_buf())
            .or_insert_with(Session::new);
        let diff = &mut session.diff;
        if diff.loading {
            diff.stale = true;
            return;
        }
        diff.loading = true;
        diff.stale = false;
        let expanded = diff.expanded.clone();
        // The first time, the diff shows as plain text while it's coloured.
        // After that it's coloured before it replaces the one on screen,
        // mostly from the cache, so it doesn't flash plain as agents work.
        let colour_now = diff.loaded && !diff.colors.is_empty();
        let cache = diff.color_cache.clone();
        let path = path.to_path_buf();
        cx.spawn(async move |this, cx| {
            let (task_path, task_base) = (path.clone(), base.clone());
            let result = cx
                .background_spawn(async move {
                    let files = diff::collect(
                        &task_path,
                        task_base.as_deref(),
                        &expanded,
                        diff::Limits::DEFAULT,
                    )?;
                    let (rows, file_rows) = build_rows(&files);
                    let colors =
                        colour_now.then(|| diff::syntax_colors(&task_path, &files, &cache));
                    anyhow::Ok((files, rows, file_rows, colors))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                let Some(session) = this.sessions.get_mut(&path) else {
                    return;
                };
                let diff = &mut session.diff;
                diff.loading = false;
                diff.loaded = true;
                diff.base = base;
                let mut colour_later = false;
                match result {
                    Ok((files, rows, file_rows, colors)) => {
                        diff.tree = Rc::new(change_tree::rows(&files, &diff.collapsed));
                        diff.files = Arc::new(files);
                        diff.rows = Rc::new(rows);
                        diff.file_rows = file_rows;
                        diff.error = None;
                        diff.generation += 1;
                        colour_later = colors.is_none();
                        diff.colors = Arc::new(colors.unwrap_or_default());
                    }
                    Err(error) => diff.error = Some(format!("{error:#}").into()),
                }
                let stale = diff.stale;
                if colour_later {
                    this.color_diff(&path, cx);
                }
                if stale {
                    this.load_diff(&path, cx);
                }
                this.reveal_in_diff(&path);
                cx.notify();
            });
        })
        .detach();
    }

    /// Highlights the diff on screen in the background.
    fn color_diff(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(diff) = self.sessions.get(path).map(|s| &s.diff) else {
            return;
        };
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
                if let Some(diff) = this.sessions.get_mut(&path).map(|s| &mut s.diff)
                    && diff.generation == generation
                {
                    diff.colors = Arc::new(colors);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    // ---------- Settings ----------

    fn open_settings(&mut self, project: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let input = cx.new(|cx| TextInput::new(".env", cx));
        let base_input = cx.new(|cx| {
            let mut input = TextInput::new("Detected automatically", cx);
            if let Some(base) = self
                .config
                .project(&project)
                .and_then(|p| p.base_branch.clone())
            {
                input.set_text(base, cx);
            }
            input
        });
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
        cx.subscribe_in(
            &base_input,
            window,
            |this, _, event, window, cx| match event {
                TextInputEvent::Submit => this.save_base_branch(cx),
                TextInputEvent::Cancel => this.close_modal(window, cx),
                TextInputEvent::Changed => cx.notify(),
            },
        )
        .detach();
        let focus = input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.modal = Some(Modal::Settings {
            project,
            input,
            base_input,
            mode: ShareMode::Link,
            error: None,
            note: None,
            unlink: None,
        });
        cx.notify();
    }

    fn add_shared_file(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::Settings {
            project,
            input,
            mode,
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
        let mode = *mode;
        let Some(config) = self.config.project_mut(&project) else {
            return;
        };
        if config.shared_files.iter().any(|f| f.path == path) {
            *error = Some(format!("{path} is already shared.").into());
            cx.notify();
            return;
        }
        if !project.join(&path).exists() {
            *note = Some(
                format!("{path} isn't in the main worktree yet. It will be shared once it is.")
                    .into(),
            );
        } else {
            *note = None;
        }
        config.shared_files.push(SharedFile { path, mode });
        input.update(cx, |input, cx| input.set_text("", cx));
        self.shared_files_changed(&project, cx);
    }

    /// Stops sharing a file. Worktrees that already have a link to it keep
    /// it until the user accepts the offer to remove those links; copies
    /// are each worktree's own and are never touched.
    fn remove_shared_file(&mut self, project: &Path, path: &str, cx: &mut Context<Self>) {
        let mut was_linked = false;
        if let Some(config) = self.config.project_mut(project) {
            was_linked = config
                .shared_files
                .iter()
                .any(|f| f.path == path && f.mode == ShareMode::Link);
            config.shared_files.retain(|f| f.path != path);
        }
        self.shared_files_changed(project, cx);
        if !was_linked {
            return;
        }
        let worktrees = self.linkable_worktrees(project);
        let (root, path) = (project.to_path_buf(), path.to_string());
        cx.spawn(async move |this, cx| {
            let links = cx
                .background_spawn({
                    let (root, path) = (root.clone(), path.clone());
                    async move { shared_files::links_to(&root, &worktrees, &path) }
                })
                .await;
            if links.is_empty() {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(Modal::Settings {
                    project, unlink, ..
                }) = &mut this.modal
                    && *project == root
                {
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
                if let Some(Modal::Settings { note, .. }) = &mut this.modal {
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
                    .filter(|w| !w.entry.is_main && !w.entry.prunable)
                    .map(|w| w.entry.path.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn toggle_share_mode(&mut self, project: &Path, path: &str, cx: &mut Context<Self>) {
        if let Some(file) = self
            .config
            .project_mut(project)
            .and_then(|c| c.shared_files.iter_mut().find(|f| f.path == path))
        {
            file.mode = match file.mode {
                ShareMode::Link => ShareMode::Copy,
                ShareMode::Copy => ShareMode::Link,
            };
        }
        self.shared_files_changed(project, cx);
    }

    /// Saves, and keeps `info/exclude` in step with the list.
    fn shared_files_changed(&mut self, project: &Path, cx: &mut Context<Self>) {
        self.save_config();
        let files = self
            .config
            .project(project)
            .map(|p| p.shared_files.clone())
            .unwrap_or_default();
        let root = project.to_path_buf();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move { shared_files::update_exclude(&root, &files) })
                .await;
            if let Err(error) = result {
                let _ = this.update(cx, |this, cx| {
                    this.show_error(format!("Couldn't update .git/info/exclude: {error:#}"));
                    cx.notify();
                });
            }
        })
        .detach();
        cx.notify();
    }

    /// Shares the files with worktrees made before they were configured.
    fn apply_shared_files_everywhere(&mut self, project: &Path, cx: &mut Context<Self>) {
        let files = self
            .config
            .project(project)
            .map(|p| p.shared_files.clone())
            .unwrap_or_default();
        let worktrees = self.linkable_worktrees(project);
        let root = project.to_path_buf();
        cx.spawn(async move |this, cx| {
            let count = worktrees.len();
            let notes = cx
                .background_spawn(async move {
                    let mut notes = Vec::new();
                    for worktree in &worktrees {
                        let results = shared_files::apply(&root, worktree, &files);
                        notes.extend(shared_files::summarize(&results));
                    }
                    notes.sort();
                    notes.dedup();
                    notes
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(Modal::Settings { note, .. }) = &mut this.modal {
                    *note = Some(if notes.is_empty() {
                        format!("Shared with {}.", plural(count, "worktree")).into()
                    } else {
                        notes.join("; ").into()
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn save_base_branch(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::Settings {
            project,
            base_input,
            error,
            note,
            ..
        }) = &mut self.modal
        else {
            return;
        };
        let value = base_input.read(cx).text().trim().to_string();
        let project = project.clone();
        if !value.is_empty() && !git::ref_exists(&project, &value) {
            *error = Some(format!("There's no branch called {value}.").into());
            cx.notify();
            return;
        }
        *note = Some(if value.is_empty() {
            "The base branch will be detected automatically.".into()
        } else {
            format!("New worktrees start from {value}, and changes are compared with it.").into()
        });
        if let Some(config) = self.config.project_mut(&project) {
            config.base_branch = (!value.is_empty()).then_some(value);
        }
        self.save_config();
        self.refresh_project(&project, cx);
        cx.notify();
    }

    fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.modal = None;
        let focus = self
            .selected
            .as_ref()
            .and_then(|s| self.sessions.get(s))
            .and_then(Session::active_item)
            .and_then(|item| item.focus_handle(cx))
            .unwrap_or_else(|| self.focus_handle.clone());
        window.focus(&focus, cx);
        cx.notify();
    }

    // ---------- Helpers ----------

    fn project(&self, root: &Path) -> Option<&Project> {
        self.projects.iter().find(|p| p.root == root)
    }

    fn project_of(&self, worktree: &Path) -> Option<&Path> {
        self.projects
            .iter()
            .find(|p| p.root == worktree || p.worktrees.iter().any(|w| w.entry.path == worktree))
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
            Some(worktree) => worktree.entry.label(),
            None => path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| crate::paths::display(path)),
        }
    }

    fn show_error(&mut self, text: impl Into<SharedString>) {
        let text = text.into();
        log::warn!("{text}");
        self.notice = Some(Notice {
            text,
            is_error: true,
        });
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
    fn new(root: PathBuf) -> Self {
        let name = root
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| crate::paths::display(&root));
        Self {
            root,
            name: name.into(),
            expanded: true,
            base: None,
            base_commit: None,
            git_dir: None,
            worktrees: Vec::new(),
            error: None,
            loaded: false,
        }
    }
}

struct ProjectState {
    base: Option<String>,
    base_commit: Option<String>,
    git_dir: Option<PathBuf>,
    worktrees: Vec<WorktreeEntry>,
}

/// A project's worktrees and base branch: a few quick Git commands.
fn load_project(root: &Path, base_override: Option<String>) -> anyhow::Result<ProjectState> {
    if !root.exists() {
        anyhow::bail!("{} no longer exists", crate::paths::display(root));
    }
    let worktrees = git::list_worktrees(root)?
        .into_iter()
        .filter(|entry| !entry.is_bare)
        .collect();
    let base = base_override.or_else(|| git::detect_base(root));
    let base_commit = base.as_deref().and_then(|base| git::resolve(root, base));
    Ok(ProjectState {
        base,
        base_commit,
        git_dir: git::common_dir(root).ok(),
        worktrees,
    })
}

struct WorktreeState {
    /// `None` when nothing that changed matters to Git.
    files: Option<anyhow::Result<BTreeMap<PathBuf, FileStatus>>>,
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
            let matters = changed
                .iter()
                .any(|p| !ignored.contains(p) && !watch::ancestors(p).any(|a| ignored.contains(a)));
            if !matters {
                return WorktreeState {
                    files: None,
                    ignored_dirs,
                };
            }
        }
    }
    WorktreeState {
        files: Some(git::changed_files(path, base.as_deref())),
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
/// leaving the centre room next to the other sidebar, if that's open.
fn sidebar_width(wanted: f32, viewport: f32, other: Option<f32>) -> f32 {
    let room = viewport - other.unwrap_or(0.) - CENTRE_MIN_WIDTH;
    let max = room.clamp(Sidebar::MIN_WIDTH, Sidebar::MAX_WIDTH);
    wanted.clamp(Sidebar::MIN_WIDTH, max).round()
}

fn build_rows(files: &[FileDiff]) -> (Vec<Row>, Vec<usize>) {
    let mut rows = Vec::new();
    let mut file_rows = Vec::new();
    for (f, file) in files.iter().enumerate() {
        file_rows.push(rows.len());
        rows.push(Row::File(f));
        if file.binary || file.too_large.is_some() || file.collapsed {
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
    (rows, file_rows)
}

/// `1.2 MB`, for files too big to show.
fn file_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

fn is_dirty_error(error: &anyhow::Error) -> bool {
    let text = format!("{error:#}");
    text.contains("modified or untracked files") || text.contains("use --force")
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

/// The longest line drawn; past this it's cut short.
const MAX_DRAWN_CHARS: usize = 400;

/// A diff line as drawn: tabs as four spaces, cut short if very long, with
/// `highlights` moved to match. Ranges that don't fall on character
/// boundaries are dropped rather than trusted.
fn display_line(
    text: &str,
    highlights: &[(Range<usize>, gpui::HighlightStyle)],
) -> (SharedString, Vec<(Range<usize>, gpui::HighlightStyle)>) {
    let mut shown = String::with_capacity(text.len().min(MAX_DRAWN_CHARS * 4));
    // Where each byte of `text` up to the cut lands in `shown`.
    let mut at = vec![usize::MAX; text.len() + 1];
    let mut cut = text.len();
    for (n, (ix, c)) in text.char_indices().enumerate() {
        if n == MAX_DRAWN_CHARS {
            cut = ix;
            break;
        }
        at[ix] = shown.len();
        if c == '\t' {
            shown.push_str("    ");
        } else {
            shown.push(c);
        }
    }
    at[cut] = shown.len();
    if cut < text.len() {
        shown.push('…');
    }
    let highlights = highlights
        .iter()
        .filter_map(|(range, style)| {
            let (start, end) = (range.start.min(cut), range.end.min(cut));
            let (start, end) = (*at.get(start)?, *at.get(end)?);
            (start < end && end != usize::MAX).then_some((start..end, *style))
        })
        .collect();
    (shown.into(), highlights)
}

/// Tabs and very long lines would break the fixed-height diff rows.
fn display_text(text: &str) -> SharedString {
    let text = text.replace('\t', "    ");
    if text.chars().count() > 400 {
        let mut short: String = text.chars().take(400).collect();
        short.push('…');
        short.into()
    } else {
        text.into()
    }
}

// ---------- Drawing ----------

fn field_label(text: &'static str) -> gpui::Div {
    div()
        .text_xs()
        .font_weight(gpui::FontWeight::SEMIBOLD)
        .text_color(theme::muted())
        .child(text)
}

/// Whether `name` is a branch already, here or on `origin`, so a worktree
/// for it checks it out instead of starting a new one.
fn branch_exists(branches: &[git::Branch], name: &str) -> bool {
    branches
        .iter()
        .any(|b| b.name == name || (b.remote && b.name.strip_prefix("origin/") == Some(name)))
}

type BranchSelect = SelectState<SearchableVec<git::Branch>>;

/// A branch in the "Start from" dropdown, found by typing part of its name.
impl SearchableListItem for git::Branch {
    type Value = String;

    fn title(&self) -> SharedString {
        self.name.clone().into()
    }

    fn value(&self) -> &String {
        &self.name
    }

    fn render(&self, _: &mut Window, _: &mut App) -> impl IntoElement {
        div()
            .flex()
            .items_center()
            .gap_2()
            .min_w_0()
            .child(Icon::GitBranch.sized(px(12.), theme::faint()))
            .child(div().truncate().child(self.name.clone()))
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

/// Where "open the folder" opens it, by its name on each platform.
const REVEAL_LABEL: &str = if cfg!(target_os = "macos") {
    "Open in Finder"
} else if cfg!(windows) {
    "Show in Explorer"
} else {
    "Open Folder"
};

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(session) = self
            .selected
            .as_ref()
            .and_then(|s| self.sessions.get_mut(s))
        {
            session.seen_at = Instant::now();
            session.bell = false;
        }

        div()
            .id("workspace")
            .key_context("Workspace")
            .track_focus(&self.focus_handle)
            .size_full()
            .relative()
            .flex()
            .bg(theme::app_bg())
            .text_color(theme::text())
            .text_sm()
            .on_action(cx.listener(Self::add_project))
            .on_action(cx.listener(|this, _: &Quit, window, cx| {
                if this.confirm_quit(window, cx) {
                    cx.quit();
                }
            }))
            .on_action(cx.listener(|this, _: &NewWorktree, window, cx| {
                let project = this
                    .selected
                    .as_deref()
                    .and_then(|s| this.project_of(s))
                    .map(Path::to_path_buf)
                    .or_else(|| this.projects.first().map(|p| p.root.clone()));
                if let Some(project) = project {
                    this.open_new_worktree(project, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NewTerminal, window, cx| {
                if let Some(path) = this.selected.clone() {
                    this.open_terminal(&path, window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &CloseTab, window, cx| this.close_active_tab(window, cx)),
            )
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.step_tab(1, window, cx)))
            .on_action(
                cx.listener(|this, _: &PreviousTab, window, cx| this.step_tab(-1, window, cx)),
            )
            .on_action(cx.listener(|this, action: &ActivateTab, window, cx| {
                let Some(path) = this.selected.clone() else {
                    return;
                };
                let len = this.sessions.get(&path).map_or(0, |s| s.items.len());
                if len > 0 {
                    this.activate(&path, action.0.min(len - 1), window, cx);
                }
            }))
            .on_action(
                cx.listener(|this, _: &NextWorktree, window, cx| this.step_worktree(1, window, cx)),
            )
            .on_action(cx.listener(|this, _: &PreviousWorktree, window, cx| {
                this.step_worktree(-1, window, cx)
            }))
            .on_action(cx.listener(|this, action: &DeleteWorktree, window, cx| {
                this.remove_worktree(action.path.clone(), window, cx)
            }))
            .on_action(cx.listener(|this, _: &ShowChanges, window, cx| {
                this.show_panel(Panel::Changes, window, cx);
                if let Some(path) = this.selected.clone() {
                    this.open_changes(&path, None, window, cx);
                }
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
                this.refresh_all(cx);
                if let Some(path) = this.selected.clone()
                    && this.diff_on_screen(&path)
                {
                    this.load_diff(&path, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleLeftSidebar, window, cx| {
                this.toggle_sidebar(Edge::Left, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleRightSidebar, window, cx| {
                this.toggle_sidebar(Edge::Right, window, cx)
            }))
            .on_drag_move(cx.listener(Self::resize_sidebar))
            .on_drop(cx.listener(|this, _: &DraggedEdge, _, _| this.save_config()))
            .when(self.config.layout.left.open, |el| {
                el.child(self.render_sidebar(cx))
            })
            .child(self.render_main(cx))
            .when(self.config.layout.right.open, |el| {
                el.child(self.render_right_sidebar(cx))
            })
            .when(self.modal.is_some(), |root| {
                root.child(self.render_modal(cx))
            })
    }
}

impl Workspace {
    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut list = div()
            .id("projects")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .px_2()
            .pb_2();

        if self.projects.is_empty() {
            list = list.child(
                div()
                    .px_2()
                    .py_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_color(theme::muted())
                    .child("Add a Git repository to get started.")
                    .child(
                        icon_button_tinted(
                            "add-first",
                            Icon::Plus,
                            Some("Add project".into()),
                            theme::accent(),
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.add_project(&AddProject, window, cx)
                        })),
                    ),
            );
        }

        for (project_ix, project) in self.projects.iter().enumerate() {
            list = list.child(self.render_project(project_ix, project, cx));
        }

        div()
            .w(px(self.config.layout.left.width))
            .flex_none()
            .h_full()
            .relative()
            .flex()
            .flex_col()
            .bg(theme::sidebar_bg())
            .border_r_1()
            .border_color(theme::border())
            .child(edge_handle(Edge::Left))
            .child(
                sidebar_heading()
                    .child(
                        div()
                            .text_xs()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::muted())
                            .child("PROJECTS"),
                    )
                    .child(
                        icon_button("add-project", Icon::Plus, None).on_click(cx.listener(
                            |this, _, window, cx| this.add_project(&AddProject, window, cx),
                        )),
                    ),
            )
            .child(list)
    }

    fn render_right_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = self.config.layout.panel;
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
                .cursor_pointer()
                .when(active, |el| el.bg(theme::selected()))
                .when(!active, |el| el.hover(|s| s.bg(theme::hover())))
                .child(
                    icon.sized(px(16.), color)
                        .group_hover(id, |s| s.text_color(theme::text())),
                )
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
            .w(px(self.config.layout.right.width))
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
                    .child(div().flex_1())
                    // Pushing sends these changes, so it's where they're shown.
                    .when_some(push_target, |el, path| {
                        let pushing = self.pushing.contains(&path);
                        el.child(
                            icon_button_tinted(
                                "push",
                                Icon::ArrowUp,
                                None,
                                if pushing {
                                    theme::faint()
                                } else {
                                    theme::muted()
                                },
                            )
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(if pushing {
                                    "Pushing…"
                                } else {
                                    "Push to origin"
                                })
                                .build(window, cx)
                            })
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.push(path.clone(), cx)),
                            ),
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
            )
            .child(body)
    }

    /// The changed files, each opening the diff at that file.
    fn render_changes_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(path) = self.selected.clone() else {
            return sidebar_hint("Pick a worktree to see its changes.").into_any_element();
        };
        let empty = DiffState::default();
        let diff = self.sessions.get(&path).map(|s| &s.diff).unwrap_or(&empty);
        if let Some(error) = &diff.error {
            return sidebar_hint(error.clone())
                .text_color(theme::red())
                .into_any_element();
        }
        if !diff.loaded {
            return sidebar_hint("Loading changes…").into_any_element();
        }
        let base = diff
            .base
            .clone()
            .unwrap_or_else(|| "the last commit".into());
        if diff.files.is_empty() {
            return sidebar_hint(format!("No changes since {base}.")).into_any_element();
        }
        let list_path = path.clone();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div()
                    .px_4()
                    .pb_2()
                    .text_xs()
                    .text_color(theme::faint())
                    .truncate()
                    .child(format!("{} since {base}", plural(diff.files.len(), "file"))),
            )
            .child(
                uniform_list(
                    "changed-files",
                    diff.tree.len(),
                    cx.processor(move |this, range: Range<usize>, _window, cx| {
                        this.render_file_rows(&list_path, range, cx)
                    }),
                )
                .track_scroll(&diff.files_scroll)
                .flex_1()
                .pb_1(),
            )
            .into_any_element()
    }

    fn render_project(
        &self,
        project_ix: usize,
        project: &Project,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let root = project.root.clone();
        let settings_root = project.root.clone();
        let arrow = if project.expanded {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        };

        div()
            .id(("project", project_ix))
            .pt_2()
            .child(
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
                                gpui_component::tooltip::Tooltip::new("Project settings")
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.open_settings(settings_root.clone(), window, cx)
                            })),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(p) = this.projects.iter_mut().find(|p| p.root == root) {
                            p.expanded = !p.expanded;
                        }
                        cx.notify();
                    })),
            )
            .when(project.expanded, |el| {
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
                            project
                                .worktrees
                                .iter()
                                .enumerate()
                                .map(|(ix, worktree)| self.render_worktree_row(ix, worktree, cx)),
                        ),
                )
            })
    }

    fn render_worktree_row(
        &self,
        ix: usize,
        worktree: &Worktree,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let path = worktree.entry.path.clone();
        let is_selected = self.selected.as_ref() == Some(&path);
        let dot = self.dot(&path, cx);
        let label = worktree.entry.label();
        let missing = worktree.entry.prunable;
        let is_main = worktree.entry.is_main;
        let menu_path = path.clone();
        let menu = move |menu: PopupMenu, _: &mut Window, _: &mut Context<PopupMenu>| {
            menu.item(
                PopupMenuItem::new("Delete Worktree…")
                    .icon(gpui_component::Icon::empty().path(Icon::Trash.path()))
                    .danger()
                    .action(Box::new(DeleteWorktree {
                        path: menu_path.clone(),
                    })),
            )
        };
        let menu_open = self.worktree_menu.as_ref() == Some(&path);
        let options = (!is_main).then(|| {
            let workspace = cx.entity().downgrade();
            let open_path = path.clone();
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
                .bg(if is_selected {
                    theme::selected()
                } else {
                    theme::hover()
                })
                .when(!menu_open, |el| {
                    el.invisible().group_hover("worktree-row", |s| s.visible())
                })
                .child(
                    Button::new(("worktree-options", ix))
                        .ghost()
                        .xsmall()
                        .icon(gpui_component::Icon::empty().path(Icon::EllipsisVertical.path()))
                        .dropdown_menu_with_anchor(gpui::Anchor::TopRight, menu.clone())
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
        });

        let row = div()
            .id(("worktree", ix))
            .group("worktree-row")
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .relative()
            .rounded_md()
            .cursor_pointer()
            .when(is_selected, |el| el.bg(theme::selected()))
            .when(!is_selected && !menu_open, |el| {
                el.hover(|s| s.bg(theme::hover()))
            })
            .when(!is_selected && menu_open, |el| el.bg(theme::hover()))
            // The name, its whole self on hover when it doesn't fit, then the
            // main worktree's house just after it, so every name starts in
            // the same place.
            .child(
                truncated::label(
                    ("worktree-name", ix),
                    crate::paths::display(&path).into(),
                    label.into(),
                    is_main.then(|| {
                        const GAP: f32 = 6.;
                        const SIZE: f32 = 13.;
                        let house = div()
                            .flex_none()
                            .ml(px(GAP))
                            .child(Icon::House.sized(px(SIZE), theme::faint()));
                        (house.into_any_element(), px(GAP + SIZE))
                    }),
                    &self.cut_labels,
                )
                .when(missing, |el| el.text_color(theme::faint()).line_through()),
            )
            .when_some(dot_meaning(dot), |el, meaning| {
                el.child(
                    div()
                        .id(("worktree-status", ix))
                        .flex_none()
                        .size(px(7.))
                        .rounded_full()
                        .bg(dot_color(dot))
                        .tooltip(move |window, cx| {
                            gpui_component::tooltip::Tooltip::new(meaning).build(window, cx)
                        }),
                )
            })
            .when_some(worktree.changes().filter(|&n| n > 0), |el, n| {
                el.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme::muted())
                        .child(n.to_string()),
                )
            })
            .children(options)
            .on_click(
                cx.listener(move |this, _, window, cx| this.select(path.clone(), window, cx)),
            );
        if is_main {
            row.into_any_element()
        } else {
            row.context_menu(menu).into_any_element()
        }
    }

    fn render_main(&mut self, cx: &mut Context<Self>) -> AnyElement {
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
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_color(if notice.is_error {
                            theme::red()
                        } else {
                            theme::muted()
                        })
                        .child(notice.text.clone()),
                )
                .child(icon_button("dismiss", Icon::X, None).on_click(cx.listener(
                    |this, _, _, cx| {
                        this.notice = None;
                        cx.notify();
                    },
                )))
        });

        let Some(path) = self.selected.clone() else {
            let hint = if self.projects.is_empty() {
                "Add a project to see its worktrees."
            } else {
                "Pick a worktree on the left."
            };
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
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_color(theme::muted())
                        .child(hint),
                )
                .into_any_element();
        };

        let label = self.worktree_label(&path);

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
                    .child(
                        div()
                            .text_lg()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .truncate()
                            .child(label),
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
                button("reveal", REVEAL_LABEL)
                    .on_click(cx.listener(move |_, _, _, cx| cx.reveal_path(&path)))
            })
            .child(self.sidebar_toggle(Edge::Right, cx));

        let tab_bar = self.render_tab_bar(&path, cx);
        let body = self.render_active_item(&path, cx);

        div()
            .flex_1()
            .min_w_0()
            .h_full()
            .flex()
            .flex_col()
            .child(header)
            .child(tab_bar)
            .children(notice)
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    /// One tab per terminal, open file and the diff, as in other editors:
    /// click to show, middle-click or × to close, drag to reorder.
    fn render_tab_bar(&self, path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let session = self.sessions.get(path);
        let items = session.map(|s| s.items.clone()).unwrap_or_default();
        let active = session.map_or(0, |s| s.active);
        let changes = self.worktree(path).and_then(|w| w.changes());
        // Files with the same name are told apart by their folder.
        let names: Vec<String> = items
            .iter()
            .filter_map(|item| match item {
                Item::Editor(editor) => Some(editor.read(cx).name()),
                _ => None,
            })
            .collect();

        let mut tabs = Vec::with_capacity(items.len());
        for (ix, item) in items.iter().enumerate() {
            let is_active = ix == active;
            let (marker, title, detail, faded, dirty): (
                Option<AnyElement>,
                SharedString,
                Option<String>,
                bool,
                bool,
            ) = match item {
                Item::Terminal { view, number } => {
                    let view = view.read(cx);
                    let dot = if view.is_active() {
                        Dot::Working
                    } else {
                        Dot::Idle
                    };
                    (
                        Some(dot_element(dot).into_any_element()),
                        view.title()
                            .unwrap_or_else(|| format!("Terminal {number}").into()),
                        None,
                        false,
                        false,
                    )
                }
                Item::Editor(editor) => {
                    let editor = editor.read(cx);
                    let name = editor.name();
                    let detail = (names.iter().filter(|n| **n == name).count() > 1)
                        .then(|| tab_folder_hint(editor.path().parent().unwrap_or(path)));
                    let marker = file_icons::file_icon(&name).into_any_element();
                    (
                        Some(marker),
                        name.into(),
                        detail,
                        editor.disk() == Disk::Deleted,
                        editor.is_dirty(),
                    )
                }
                Item::Changes => (
                    Some(CHANGES_ICON.view(theme::yellow()).into_any_element()),
                    match changes {
                        Some(n) if n > 0 => format!("Changes ({n})").into(),
                        _ => "Changes".into(),
                    },
                    None,
                    false,
                    false,
                ),
            };
            let group: SharedString = format!("tab-{ix}").into();
            let worktree = path.to_path_buf();
            let dragged = DraggedTab {
                worktree: worktree.clone(),
                ix,
                title: title.clone(),
            };
            let (close_path, middle_path, click_path) =
                (worktree.clone(), worktree.clone(), worktree.clone());
            tabs.push(
                div()
                    .id(("tab", ix))
                    .group(group.clone())
                    .flex_none()
                    .max_w(px(240.))
                    .h_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .pl_3()
                    .pr_1()
                    .border_r_1()
                    .border_color(theme::border())
                    .cursor_pointer()
                    .when(is_active, |el| {
                        el.bg(theme::app_bg()).text_color(theme::text())
                    })
                    .when(!is_active, |el| {
                        el.text_color(theme::muted())
                            .hover(|s| s.bg(theme::hover()))
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.activate(&click_path, ix, window, cx)
                    }))
                    .on_mouse_up(
                        MouseButton::Middle,
                        cx.listener(move |this, _, window, cx| {
                            this.close_item(&middle_path, ix, window, cx)
                        }),
                    )
                    .on_drag(dragged, |tab, _, _, cx| cx.new(|_| tab.clone()))
                    .drag_over::<DraggedTab>(|style, _, _, _| style.bg(theme::selected()))
                    .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                        this.drop_tab(dragged, ix, cx)
                    }))
                    .children(marker)
                    .child(
                        div()
                            .min_w_0()
                            .truncate()
                            .when(faded, |el| el.line_through().text_color(theme::faint()))
                            .child(title),
                    )
                    .children(detail.map(|detail| {
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme::faint())
                            .child(detail)
                    }))
                    .child(
                        div()
                            .id(("close-tab", ix))
                            .group("tab-close")
                            .flex_none()
                            .size(px(18.))
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded_sm()
                            .hover(|s| s.bg(theme::selected()))
                            // Unsaved: a dot that turns into × on hover.
                            .when(dirty, |el| {
                                el.child(unsaved_dot().group_hover(group.clone(), |s| s.hidden()))
                                    .child(
                                        div()
                                            .hidden()
                                            .group_hover(group.clone(), |s| s.flex())
                                            .child(close_icon()),
                                    )
                            })
                            .when(!dirty && !is_active, |el| {
                                el.invisible().group_hover(group.clone(), |s| s.visible())
                            })
                            .when(!dirty, |el| el.child(close_icon()))
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.close_item(&close_path, ix, window, cx)
                            })),
                    ),
            );
        }

        let new_terminal_path = path.to_path_buf();
        let tab_scroll = session.map(|s| s.tab_scroll.clone()).unwrap_or_default();
        div()
            .h(px(34.))
            .flex_none()
            .flex()
            .bg(theme::sidebar_bg())
            .border_t_1()
            .border_b_1()
            .border_color(theme::border())
            .text_sm()
            .child(
                div()
                    .id("tabs")
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .flex()
                    .overflow_x_scroll()
                    .track_scroll(&tab_scroll)
                    .children(tabs),
            )
            .child(
                div()
                    .id("new-terminal")
                    .group("new-terminal")
                    .flex_none()
                    .h_full()
                    .flex()
                    .items_center()
                    .px_3()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .child(
                        Icon::Plus
                            .view(theme::muted())
                            .group_hover("new-terminal", |s| s.text_color(theme::text())),
                    )
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.open_terminal(&new_terminal_path, window, cx)
                    })),
            )
            .into_any_element()
    }

    fn render_active_item(&self, path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let item = self
            .sessions
            .get(path)
            .and_then(Session::active_item)
            .cloned();
        match item {
            Some(Item::Terminal { view, .. }) => div()
                .size_full()
                .bg(theme::terminal_bg())
                .pl_2()
                .pt_1()
                .child(view)
                .into_any_element(),
            Some(Item::Editor(editor)) => editor.into_any_element(),
            Some(Item::Changes) => self.render_changes(path, cx),
            None => {
                let (terminal_path, changes_path) = (path.to_path_buf(), path.to_path_buf());
                div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .text_color(theme::muted())
                    .child("Nothing open in this worktree.")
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
                    .child(
                        button(
                            "first-changes",
                            format!("See the changes ({})", shortcut_shift("G")),
                        )
                        .text_color(theme::accent())
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.open_changes(&changes_path, None, window, cx)
                            },
                        )),
                    )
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
        icon_button_tinted(id, icon, None, color)
            .on_click(cx.listener(move |this, _, window, cx| this.toggle_sidebar(edge, window, cx)))
    }

    fn render_changes(&self, path: &Path, cx: &mut Context<Self>) -> AnyElement {
        let empty = DiffState::default();
        let diff = self.sessions.get(path).map(|s| &s.diff).unwrap_or(&empty);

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
        if let Some(error) = &diff.error {
            return message(error.clone(), theme::red());
        }
        if !diff.loaded {
            return message("Loading changes…".into(), theme::muted());
        }
        if diff.files.is_empty() {
            let base = diff
                .base
                .clone()
                .unwrap_or_else(|| "the last commit".into());
            return message(format!("No changes since {base}.").into(), theme::muted());
        }

        // Only the rows on screen are drawn: a big change has hundreds of
        // thousands of lines.
        let path = path.to_path_buf();
        uniform_list(
            "diff",
            diff.rows.len(),
            cx.processor(move |this, range: Range<usize>, _window, cx| {
                this.render_diff_rows(&path, range, cx)
            }),
        )
        .track_scroll(&diff.scroll)
        .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
        .size_full()
        .font_family(theme::MONO_FONT)
        .text_xs()
        .into_any_element()
    }

    /// The CHANGES tree's rows: folders open and close, a file shows its
    /// change in the review.
    fn render_file_rows(
        &self,
        path: &Path,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(diff) = self.sessions.get(path).map(|s| &s.diff) else {
            return Vec::new();
        };
        range
            .filter_map(|ix| diff.tree.get(ix).map(|row| (ix, row)))
            .filter_map(|(ix, row)| match row {
                ChangeRow::Folder {
                    path: folder,
                    label,
                    depth,
                    expanded,
                } => {
                    let (worktree, folder) = (path.to_path_buf(), folder.clone());
                    let name = label.rsplit('/').next().unwrap_or(label);
                    Some(
                        tree_row(("change", ix), *depth)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .child(tree_chevron(Some(*expanded)))
                            .child(file_icons::folder_icon(name, *expanded))
                            .child(div().min_w_0().truncate().child(label.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.toggle_change_folder(&worktree, folder.clone(), cx)
                            }))
                            .into_any_element(),
                    )
                }
                ChangeRow::File { file, depth } => {
                    let file = diff.files.get(*file)?;
                    let (worktree, file_path) = (path.to_path_buf(), file.path.clone());
                    let full_path: SharedString = file.path.clone().into();
                    let name = file
                        .path
                        .rsplit('/')
                        .next()
                        .unwrap_or(&file.path)
                        .to_string();
                    let counts = match file.too_large {
                        Some(bytes) => div().text_color(theme::faint()).child(file_size(bytes)),
                        None => div()
                            .flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_color(theme::green())
                                    .child(format!("+{}", file.additions)),
                            )
                            .child(
                                div()
                                    .text_color(theme::red())
                                    .child(format!("−{}", file.deletions)),
                            ),
                    };
                    Some(
                        tree_row(("change", ix), *depth)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .child(tree_chevron(None))
                            .child(file_icons::file_icon(&name))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(status_color(file.status))
                                    .child(name),
                            )
                            .child(counts.flex_none().text_xs())
                            .child(
                                div()
                                    .w_3()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(status_color(file.status))
                                    .child(file.status.letter()),
                            )
                            .tooltip(move |window, cx| {
                                gpui_component::tooltip::Tooltip::new(full_path.clone())
                                    .build(window, cx)
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_changes(&worktree, Some(file_path.clone()), window, cx)
                            }))
                            .into_any_element(),
                    )
                }
            })
            .collect()
    }

    /// Opens or closes a folder in the CHANGES tree.
    fn toggle_change_folder(&mut self, worktree: &Path, folder: String, cx: &mut Context<Self>) {
        let Some(diff) = self.sessions.get_mut(worktree).map(|s| &mut s.diff) else {
            return;
        };
        if !diff.collapsed.remove(&folder) {
            diff.collapsed.insert(folder);
        }
        diff.tree = Rc::new(change_tree::rows(&diff.files, &diff.collapsed));
        cx.notify();
    }

    /// Shows a file that was collapsed for being big.
    fn expand_file(&mut self, worktree: &Path, file: String, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get_mut(worktree)
            && session.diff.expanded.insert(file)
        {
            self.load_diff(worktree, cx);
            cx.notify();
        }
    }

    fn render_diff_rows(
        &self,
        path: &Path,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(diff) = self.sessions.get(path).map(|s| &s.diff) else {
            return Vec::new();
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
        range
            .filter_map(|ix| diff.rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let base = div()
                    .id(("row", ix))
                    .h(px(20.))
                    .flex()
                    .items_center()
                    .min_w_full()
                    .whitespace_nowrap();
                match row {
                    Row::File(file_ix) => {
                        let file = &diff.files[*file_ix];
                        let name = match &file.old_path {
                            Some(old) => format!("{old} → {}", file.path),
                            None => file.path.clone(),
                        };
                        base.px_3()
                            .gap_2()
                            .bg(theme::panel_bg())
                            .border_t_1()
                            .border_color(theme::border())
                            .child(
                                div()
                                    .text_color(status_color(file.status))
                                    .child(file.status.letter()),
                            )
                            .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(name))
                            .into_any_element()
                    }
                    Row::Note(f) => {
                        let file = &diff.files[*f];
                        let text = if file.binary {
                            "Binary file, not shown".to_string()
                        } else if let Some(bytes) = file.too_large {
                            format!("New file of {}, too big to show", file_size(bytes))
                        } else {
                            format!(
                                "{} changed lines, not shown",
                                file.additions + file.deletions
                            )
                        };
                        let opening = file.collapsed && diff.expanded.contains(&file.path);
                        base.px_3()
                            .gap_3()
                            .text_color(theme::muted())
                            .child(text)
                            .when(file.collapsed, |el| {
                                let worktree = path.to_path_buf();
                                let name = file.path.clone();
                                el.child(if opening {
                                    div()
                                        .text_color(theme::faint())
                                        .child("Loading…")
                                        .into_any_element()
                                } else {
                                    button(("show-diff", ix), "Show diff")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.expand_file(&worktree, name.clone(), cx)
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
                    Row::Hunk(f, h) => base
                        .px_3()
                        .bg(theme::hunk_bg())
                        .text_color(theme::accent().opacity(0.8))
                        .child(display_text(&diff.files[*f].hunks[*h].header))
                        .into_any_element(),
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
                        let (text, highlights) = display_line(&line.text, &highlights);
                        base.when_some(bg, |el, bg| el.bg(bg))
                            .child(number(line.old))
                            .child(number(line.new))
                            .child(
                                div()
                                    .w(px(16.))
                                    .flex_none()
                                    .text_color(theme::faint())
                                    .child(sign),
                            )
                            .child(
                                div()
                                    .pr_4()
                                    .text_color(color)
                                    .child(gpui::StyledText::new(text).with_highlights(highlights)),
                            )
                            .into_any_element()
                    }
                }
            })
            .collect()
    }

    fn render_modal(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let panel = match &self.modal {
            Some(Modal::NewWorktree {
                project,
                input,
                start,
                branches,
                error,
                busy,
            }) => {
                let name = self
                    .project(project)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                let branch = input.read(cx).text().trim().to_string();
                let target = (!branch.is_empty())
                    .then(|| git::default_worktree_path(&self.worktrees_home, project, &branch));
                let existing = !branch.is_empty() && branch_exists(branches, &branch);
                div()
                    .flex()
                    .flex_col()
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
                        Select::new(start)
                            .placeholder("The current commit")
                            .search_placeholder("Find a branch")
                            .menu_max_h(px(260.))
                            .disabled(existing),
                    )
                    .when(existing, |el| {
                        el.child(div().text_xs().text_color(theme::muted()).child(format!(
                            "{branch} already exists, so it's checked out as it is."
                        )))
                    })
                    .when_some(error.clone(), |el, e| {
                        el.child(div().text_color(theme::red()).child(e))
                    })
                    .child(
                        div()
                            .flex()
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
            Some(Modal::Settings {
                project,
                input,
                base_input,
                mode,
                error,
                note,
                unlink,
            }) => {
                let name = self
                    .project(project)
                    .map(|p| p.name.clone())
                    .unwrap_or_default();
                let detected = self
                    .project(project)
                    .and_then(|p| p.base.clone())
                    .unwrap_or_else(|| "none found".into());
                let files = self
                    .config
                    .project(project)
                    .map(|p| p.shared_files.clone())
                    .unwrap_or_default();
                let mode = *mode;
                let root = project.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .child(div().flex_1().text_base().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("{name} settings")))
                            .child(icon_button("close-settings", Icon::X, None).on_click(cx.listener(|this, _, window, cx| this.close_modal(window, cx)))),
                    )
                    .child(div().text_xs().text_color(theme::faint()).truncate().child(crate::paths::display(project)))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Shared files"))
                    .child(div().text_color(theme::muted()).child(
                        "New worktrees get these from the main worktree. Link shares one file; Copy gives each worktree its own. Both are kept out of Git.",
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .when(files.is_empty(), |el| el.child(div().text_color(theme::faint()).child("Nothing shared yet.")))
                            .children(files.into_iter().enumerate().map(|(ix, file)| {
                                let (toggle_root, remove_root) = (root.clone(), root.clone());
                                let (toggle_path, remove_path) = (file.path.clone(), file.path.clone());
                                div()
                                    .id(("shared", ix))
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .rounded_md()
                                    .bg(theme::terminal_bg())
                                    .child(div().flex_1().min_w_0().truncate().font_family(theme::MONO_FONT).child(file.path))
                                    .child(
                                        button(("mode", ix), match file.mode {
                                            ShareMode::Link => "Link",
                                            ShareMode::Copy => "Copy",
                                        })
                                        .on_click(cx.listener(move |this, _, _, cx| this.toggle_share_mode(&toggle_root, &toggle_path, cx))),
                                    )
                                    .child(
                                        icon_button(("unshare", ix), Icon::X, None)
                                            .on_click(cx.listener(move |this, _, _, cx| this.remove_shared_file(&remove_root, &remove_path, cx))),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().flex_1().child(input.clone()))
                            .child(
                                button("new-mode", match mode {
                                    ShareMode::Link => "Link",
                                    ShareMode::Copy => "Copy",
                                })
                                .on_click(cx.listener(|this, _, _, cx| {
                                    if let Some(Modal::Settings { mode, .. }) = &mut this.modal {
                                        *mode = match mode {
                                            ShareMode::Link => ShareMode::Copy,
                                            ShareMode::Copy => ShareMode::Link,
                                        };
                                    }
                                    cx.notify();
                                })),
                            )
                            .child(button("add-shared", "Add").on_click(cx.listener(|this, _, _, cx| this.add_shared_file(cx)))),
                    )
                    .when_some(unlink.clone(), |el, (path, links)| {
                        let root = root.clone();
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_2()
                                .p_3()
                                .rounded_md()
                                .border_1()
                                .border_color(theme::border())
                                .child(div().text_color(theme::muted()).child(format!(
                                    "{path} is still linked in {}. Remove those links? The file in the main worktree stays.",
                                    plural(links.len(), "worktree")
                                )))
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap_2()
                                        .child(button("keep-links", "Keep links").on_click(cx.listener(|this, _, _, cx| {
                                            if let Some(Modal::Settings { unlink, .. }) = &mut this.modal {
                                                *unlink = None;
                                            }
                                            cx.notify();
                                        })))
                                        .child(
                                            danger_button("remove-links", "Remove links")
                                                .on_click(cx.listener(move |this, _, _, cx| this.remove_links(&root, cx))),
                                        ),
                                ),
                        )
                    })
                    .child({
                        let root = root.clone();
                        div().child(
                            button("apply-shared", "Share with existing worktrees")
                                .on_click(cx.listener(move |this, _, _, cx| this.apply_shared_files_everywhere(&root, cx))),
                        )
                    })
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child("Base branch"))
                    .child(div().text_color(theme::muted()).child(format!(
                        "New worktrees start here, and Changes compares against it. Detected: {detected}. Press Enter to save."
                    )))
                    .child(base_input.clone())
                    .when_some(error.clone(), |el, e| el.child(div().text_color(theme::red()).child(e)))
                    .when_some(note.clone(), |el, n| el.child(div().text_color(theme::muted()).child(n)))
                    .child(
                        div().flex().justify_between().pt_2().border_t_1().border_color(theme::border()).child(
                            danger_button("remove-project", "Remove project from Heatblast")
                                .on_click(cx.listener(move |this, _, window, cx| this.remove_project(&root, window, cx))),
                        ),
                    )
                    .into_any_element()
            }
            None => div().into_any_element(),
        };

        // Only Settings can grow taller than the window. A scrolling box
        // clips what's drawn from inside it, popups too, so the others
        // don't scroll, and the branch dropdown can open past the edge.
        let scrolls = matches!(self.modal, Some(Modal::Settings { .. }));
        div()
            .id("modal-backdrop")
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(theme::overlay())
            .occlude()
            .on_click(cx.listener(|this, _, window, cx| this.close_modal(window, cx)))
            .child(
                div()
                    .id("modal")
                    .w(px(520.))
                    .max_h(px(640.))
                    .when(scrolls, |el| el.overflow_y_scroll())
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

#[cfg(test)]
#[path = "workspace_tests.rs"]
mod tests;
