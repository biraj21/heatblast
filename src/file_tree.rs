//! The right sidebar's file tree: the selected worktree's files, read one
//! folder at a time as folders are opened, so a repository with a huge
//! `node_modules` costs nothing until someone opens it.
//!
//! - `folders`: what each opened folder held when last read. The file
//!   watcher re-reads only the folders that changed.
//! - `expanded`: which folders are open, kept while the worktree's session
//!   lives, across switching worktrees.
//! - `rows`: the open folders flattened into what's drawn, rebuilt when
//!   either of the above changes. Only the rows on screen are drawn.
//!
//! Copy and Paste work on the selected entry. Copy puts its path on the
//! clipboard as text, so pasting into a terminal types it, with the path
//! attached for Heatblast; Paste takes that, or files copied in Finder or
//! Explorer, and copies them into the selected folder (`paste.rs`).
//!
//! Ignore rules come from Git itself (`git::ignored`), so they match `git
//! status` exactly. Symbolic links are shown and marked but never followed
//! on their own, so a link loop can't hang the tree.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::{
    App, ClipboardEntry, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, KeyBinding,
    MouseButton, ScrollStrategy, SharedString, UniformListScrollHandle, Window, actions, div,
    prelude::*, px, uniform_list,
};
use gpui_component::menu::ContextMenuExt as _;
use serde::{Deserialize, Serialize};

use crate::diff::FileStatus;
use crate::file_icons;
use crate::git;
use crate::icons::Icon;
use crate::theme;

actions!(
    file_tree,
    [
        SelectPrevious,
        SelectNext,
        Collapse,
        Expand,
        Activate,
        Copy,
        Paste
    ]
);

pub fn key_bindings() -> Vec<KeyBinding> {
    let context = Some("FileTree");
    vec![
        KeyBinding::new("up", SelectPrevious, context),
        KeyBinding::new("down", SelectNext, context),
        KeyBinding::new("left", Collapse, context),
        KeyBinding::new("right", Expand, context),
        KeyBinding::new("enter", Activate, context),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-c"
            } else {
                "ctrl-c"
            },
            Copy,
            context,
        ),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-v"
            } else {
                "ctrl-v"
            },
            Paste,
            context,
        ),
    ]
}

/// What Copy attaches to the clipboard's text: the files, by full path, so
/// they paste into any worktree.
#[derive(Serialize, Deserialize)]
struct CopiedFiles {
    heatblast_files: Vec<PathBuf>,
}

/// The files on the clipboard: copied in Finder or Explorer, or by Copy
/// here. Plain text is never taken for a path.
pub fn clipboard_files(item: &ClipboardItem) -> Vec<PathBuf> {
    for entry in item.entries() {
        match entry {
            ClipboardEntry::ExternalPaths(paths) => return paths.paths().to_vec(),
            ClipboardEntry::String(text) => {
                if let Some(copied) = text.metadata_json::<CopiedFiles>() {
                    return copied.heatblast_files;
                }
            }
            ClipboardEntry::Image(_) => {}
        }
    }
    Vec::new()
}

/// A file being dragged out of the tree, by its full path. Terminals take
/// it and type the path.
pub struct DraggedFile(pub PathBuf);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    File,
    Dir,
    /// A symbolic link, to a folder or not. A linked folder opens only when
    /// clicked.
    Link {
        to_dir: bool,
    },
}

impl Kind {
    fn is_dir(self) -> bool {
        matches!(self, Kind::Dir | Kind::Link { to_dir: true })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: String,
    /// Relative to the worktree.
    pub path: PathBuf,
    pub kind: Kind,
    pub ignored: bool,
}

enum Folder {
    Loaded(Vec<Entry>),
    Failed(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Entry {
        depth: usize,
        entry: Entry,
        expanded: bool,
    },
    /// A folder that couldn't be read, shown in its place.
    Error { depth: usize, message: SharedString },
}

pub enum TreeEvent {
    /// A file was clicked: open it in an editor.
    Open(PathBuf),
    /// Pasting failed, with what to tell the user.
    Failed(String),
}

pub struct FileTree {
    root: PathBuf,
    focus_handle: FocusHandle,
    folders: HashMap<PathBuf, Folder>,
    expanded: BTreeSet<PathBuf>,
    selected: Option<PathBuf>,
    rows: Rc<Vec<Row>>,
    scroll: UniformListScrollHandle,
    statuses: Arc<BTreeMap<PathBuf, FileStatus>>,
    folder_statuses: HashMap<PathBuf, FileStatus>,
    /// Folders being read, and those to read again when that finishes.
    reading: HashSet<PathBuf>,
    read_again: HashSet<PathBuf>,
    /// What to select once its row appears: a file just pasted.
    select_when_shown: Option<PathBuf>,
}

impl EventEmitter<TreeEvent> for FileTree {}

impl Focusable for FileTree {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl FileTree {
    pub fn new(root: PathBuf, cx: &mut Context<Self>) -> Self {
        let mut tree = Self {
            root,
            focus_handle: cx.focus_handle(),
            folders: HashMap::new(),
            expanded: BTreeSet::from([PathBuf::new()]),
            selected: None,
            rows: Rc::default(),
            scroll: UniformListScrollHandle::new(),
            statuses: Arc::default(),
            folder_statuses: HashMap::new(),
            reading: HashSet::new(),
            read_again: HashSet::new(),
            select_when_shown: None,
        };
        tree.read_folder(PathBuf::new(), cx);
        tree
    }

    /// Git's changes in this worktree, to colour files and their folders.
    pub fn set_statuses(
        &mut self,
        statuses: Arc<BTreeMap<PathBuf, FileStatus>>,
        cx: &mut Context<Self>,
    ) {
        if Arc::ptr_eq(&self.statuses, &statuses) {
            return;
        }
        self.folder_statuses = roll_up(&statuses);
        self.statuses = statuses;
        cx.notify();
    }

    /// Re-reads the open folders that `paths` (relative) are in.
    pub fn files_changed(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let mut folders = BTreeSet::new();
        for path in paths {
            if path.file_name().is_some_and(|name| name == ".gitignore") {
                // What's ignored below it may have changed anywhere.
                self.reload_all(cx);
                return;
            }
            // The folder it's in, and the path itself if it's a folder whose
            // contents were replaced.
            folders.insert(path.parent().map(Path::to_path_buf).unwrap_or_default());
            folders.insert(path.clone());
        }
        for folder in folders {
            if self.folders.contains_key(&folder) {
                self.read_folder(folder, cx);
            }
        }
    }

    /// Re-reads every open folder, as when ignore rules change.
    pub fn reload_all(&mut self, cx: &mut Context<Self>) {
        let folders: Vec<PathBuf> = self.folders.keys().cloned().collect();
        for folder in folders {
            self.read_folder(folder, cx);
        }
    }

    fn read_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if !self.reading.insert(folder.clone()) {
            self.read_again.insert(folder);
            return;
        }
        let root = self.root.clone();
        let ignored = self.entry(&folder).is_some_and(|e| e.ignored);
        cx.spawn(async move |this, cx| {
            let task_folder = folder.clone();
            let result = cx
                .background_spawn(async move { read_entries(&root, &task_folder, ignored) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.reading.remove(&folder);
                match result {
                    Ok(entries) => {
                        this.folders.insert(folder.clone(), Folder::Loaded(entries));
                    }
                    // Gone, so its parent's next read drops it.
                    Err(error)
                        if error.kind() == std::io::ErrorKind::NotFound
                            && !folder.as_os_str().is_empty() =>
                    {
                        this.folders.remove(&folder);
                    }
                    Err(error) => {
                        this.folders.insert(
                            folder.clone(),
                            Folder::Failed(format!("Can't read this folder: {error}").into()),
                        );
                    }
                }
                if this.read_again.remove(&folder) {
                    this.read_folder(folder, cx);
                }
                this.rebuild();
                cx.notify();
            });
        })
        .detach();
    }

    fn rebuild(&mut self) {
        self.rows = Rc::new(flatten(&self.folders, &self.expanded));
        if let Some(wanted) = &self.select_when_shown
            && let Some(ix) = self
                .rows
                .iter()
                .position(|row| row_path(row) == Some(wanted))
        {
            self.selected = self.select_when_shown.take();
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        // Keep the selection, unless what was selected is gone.
        if let Some(selected) = &self.selected
            && !self.rows.iter().any(|row| row_path(row) == Some(selected))
        {
            self.selected = None;
        }
    }

    fn entry(&self, path: &Path) -> Option<&Entry> {
        let parent = path.parent()?;
        match self.folders.get(parent)? {
            Folder::Loaded(entries) => entries.iter().find(|e| e.path == path),
            Folder::Failed(_) => None,
        }
    }

    pub fn toggle(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_path_buf());
            if !self.folders.contains_key(path) {
                self.read_folder(path.to_path_buf(), cx);
            }
        }
        self.rebuild();
        cx.notify();
    }

    /// What a click does: folders open and close, files open in an editor.
    pub fn activate(&mut self, path: &Path, cx: &mut Context<Self>) {
        let Some(entry) = self.entry(path).cloned() else {
            return;
        };
        self.selected = Some(path.to_path_buf());
        if entry.kind.is_dir() {
            self.toggle(path, cx);
        } else {
            cx.emit(TreeEvent::Open(path.to_path_buf()));
        }
        cx.notify();
    }

    /// Copy: the selected entry's full path, as text and for Paste.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = &self.selected else {
            return;
        };
        let full = self.root.join(selected);
        cx.write_to_clipboard(ClipboardItem::new_string_with_json_metadata(
            full.to_string_lossy().into_owned(),
            CopiedFiles {
                heatblast_files: vec![full],
            },
        ));
    }

    /// Paste: the clipboard's files, copied into the selected folder, or
    /// the selected file's folder, or the top. The copy runs off the UI
    /// thread; a big folder takes a while.
    fn paste(&mut self, cx: &mut Context<Self>) {
        let sources = cx
            .read_from_clipboard()
            .map(|item| clipboard_files(&item))
            .unwrap_or_default();
        if sources.is_empty() {
            return;
        }
        let folder = match &self.selected {
            Some(path) if self.entry(path).is_some_and(|e| e.kind.is_dir()) => path.clone(),
            Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
            None => PathBuf::new(),
        };
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let into = root.join(&folder);
            let (created, error) = cx
                .background_spawn(async move { crate::paste::paste_into(&sources, &into) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(first) = created.first().and_then(|p| p.strip_prefix(&root).ok()) {
                    this.select_when_shown = Some(first.to_path_buf());
                    this.expanded.insert(folder.clone());
                    this.read_folder(folder, cx);
                }
                if let Some(error) = error {
                    cx.emit(TreeEvent::Failed(format!("{error:#}")));
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn selected_index(&self) -> Option<usize> {
        let selected = self.selected.as_ref()?;
        self.rows
            .iter()
            .position(|row| row_path(row) == Some(selected))
    }

    fn select_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(path) = self.rows.get(ix).and_then(row_path) {
            self.selected = Some(path.clone());
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    fn step(&mut self, forward: bool, cx: &mut Context<Self>) {
        let paths: Vec<usize> = (0..self.rows.len())
            .filter(|&ix| row_path(&self.rows[ix]).is_some())
            .collect();
        let Some(&first) = paths.first() else {
            return;
        };
        let next = match self.selected_index() {
            None => first,
            Some(ix) => {
                let at = paths.iter().position(|&p| p == ix).unwrap_or(0);
                let at = if forward {
                    (at + 1).min(paths.len() - 1)
                } else {
                    at.saturating_sub(1)
                };
                paths[at]
            }
        };
        self.select_index(next, cx);
    }

    /// Left: close the selected folder, or else go to its parent.
    fn collapse(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        if self.expanded.contains(&selected) {
            self.toggle(&selected, cx);
        } else if let Some(parent) = selected.parent().filter(|p| !p.as_os_str().is_empty())
            && let Some(ix) = self
                .rows
                .iter()
                .position(|row| row_path(row) == Some(&parent.to_path_buf()))
        {
            self.select_index(ix, cx);
        }
    }

    /// Right: open the selected folder, or else go to its first entry.
    fn expand(&mut self, cx: &mut Context<Self>) {
        let Some(selected) = self.selected.clone() else {
            return;
        };
        if !self.entry(&selected).is_some_and(|e| e.kind.is_dir()) {
            return;
        }
        if !self.expanded.contains(&selected) {
            self.toggle(&selected, cx);
        } else if let Some(ix) = self.selected_index()
            && self
                .rows
                .get(ix + 1)
                .and_then(row_path)
                .is_some_and(|p| p.parent() == Some(&selected))
        {
            self.select_index(ix + 1, cx);
        }
    }

    fn status_of(&self, entry: &Entry) -> Option<FileStatus> {
        if entry.kind.is_dir() {
            self.folder_statuses.get(&entry.path).copied()
        } else {
            self.statuses.get(&entry.path).copied()
        }
    }

    fn render_rows(
        &self,
        range: Range<usize>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        let focused = self.focus_handle.is_focused(window);
        range
            .filter_map(|ix| self.rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let depth = match row {
                    Row::Entry { depth, .. } | Row::Error { depth, .. } => *depth,
                };
                let base = tree_row(("tree-row", ix), depth);
                match row {
                    Row::Error { message, .. } => base
                        .text_color(theme::red())
                        .text_xs()
                        .child(div().truncate().child(message.clone()))
                        .into_any_element(),
                    Row::Entry {
                        entry, expanded, ..
                    } => {
                        let selected = self.selected.as_ref() == Some(&entry.path);
                        let status = self.status_of(entry);
                        let color = match status {
                            Some(status) => status_color(status),
                            None if entry.ignored => theme::faint(),
                            None => theme::text(),
                        };
                        let path = entry.path.clone();
                        let full = self.root.join(&entry.path);
                        let name: SharedString = entry.name.clone().into();
                        base.cursor_pointer()
                            .when(selected, |el| {
                                el.bg(if focused {
                                    theme::selected()
                                } else {
                                    theme::hover()
                                })
                            })
                            .when(!selected, |el| el.hover(|s| s.bg(theme::hover())))
                            .child(tree_chevron(entry.kind.is_dir().then_some(*expanded)))
                            .child(
                                if entry.kind.is_dir() {
                                    file_icons::folder_icon(&entry.name, *expanded)
                                } else {
                                    file_icons::file_icon(&entry.name)
                                }
                                // Ignored files are dimmed, icon and all, as in VS Code.
                                .when(entry.ignored, |icon| icon.opacity(0.5)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .text_color(color)
                                    .child(name.clone()),
                            )
                            .when(matches!(entry.kind, Kind::Link { .. }), |el| {
                                el.child(Icon::Link.sized(px(12.), theme::faint()))
                            })
                            .when_some(status.filter(|_| !entry.kind.is_dir()), |el, status| {
                                el.child(div().flex_1()).child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(status_color(status))
                                        .child(status.letter()),
                                )
                            })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, window, cx| {
                                    window.focus(&this.focus_handle, cx);
                                }),
                            )
                            // A right click picks the row the menu acts on.
                            .on_mouse_down(MouseButton::Right, {
                                let path = entry.path.clone();
                                cx.listener(move |this, _, window, cx| {
                                    window.focus(&this.focus_handle, cx);
                                    this.select_when_shown = None;
                                    this.selected = Some(path.clone());
                                    cx.notify();
                                })
                            })
                            .on_click(cx.listener(move |this, _, _, cx| this.activate(&path, cx)))
                            .on_drag(DraggedFile(full), move |_, _, _, cx| {
                                cx.new(|_| DragLabel(name.clone()))
                            })
                            .into_any_element()
                    }
                }
            })
            .collect()
    }
}

#[cfg(test)]
impl FileTree {
    /// The rows as names indented by depth, for tests.
    pub fn outline(&self) -> Vec<String> {
        self.rows
            .iter()
            .map(|row| match row {
                Row::Entry { depth, entry, .. } => format!("{}{}", "  ".repeat(*depth), entry.name),
                Row::Error { depth, message } => format!("{}{message}", "  ".repeat(*depth)),
            })
            .collect()
    }

    pub fn status(&self, path: &str) -> Option<FileStatus> {
        let entry = self.entry(Path::new(path))?;
        self.status_of(entry)
    }

    pub fn is_ignored(&self, path: &str) -> bool {
        self.entry(Path::new(path)).is_some_and(|e| e.ignored)
    }

    pub fn selected(&self) -> Option<&Path> {
        self.selected.as_deref()
    }

    pub fn select(&mut self, path: Option<&str>) {
        self.selected = path.map(PathBuf::from);
    }
}

impl Render for FileTree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("file-tree")
            .key_context("FileTree")
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(true, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(false, cx)))
            .on_action(cx.listener(|this, _: &Collapse, _, cx| this.collapse(cx)))
            .on_action(cx.listener(|this, _: &Expand, _, cx| this.expand(cx)))
            .on_action(cx.listener(|this, _: &Activate, _, cx| {
                if let Some(path) = this.selected.clone() {
                    this.activate(&path, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .child(
                uniform_list(
                    "file-tree-rows",
                    self.rows.len(),
                    cx.processor(|this, range: Range<usize>, window, cx| {
                        this.render_rows(range, window, cx)
                    }),
                )
                .track_scroll(&self.scroll)
                .size_full()
                .py_1(),
            )
            .context_menu({
                let tree = cx.entity().downgrade();
                let focus = self.focus_handle.clone();
                move |menu, _, cx| {
                    let selected = tree
                        .upgrade()
                        .is_some_and(|tree| tree.read(cx).selected.is_some());
                    let files = cx
                        .read_from_clipboard()
                        .is_some_and(|item| !clipboard_files(&item).is_empty());
                    menu.action_context(focus.clone())
                        .menu_with_enable("Copy", Box::new(Copy), selected)
                        .menu_with_enable("Paste", Box::new(Paste), files)
                }
            })
    }
}

/// What's drawn under the pointer while a file is dragged.
struct DragLabel(SharedString);

impl Render for DragLabel {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(theme::panel_bg())
            .border_1()
            .border_color(theme::border())
            .text_sm()
            .text_color(theme::text())
            .child(self.0.clone())
    }
}

pub fn status_color(status: FileStatus) -> gpui::Hsla {
    match status {
        FileStatus::Added | FileStatus::Untracked => theme::green(),
        FileStatus::Deleted => theme::red(),
        FileStatus::Modified => theme::yellow(),
        FileStatus::Renamed => theme::accent(),
    }
}

fn row_path(row: &Row) -> Option<&PathBuf> {
    match row {
        Row::Entry { entry, .. } => Some(&entry.path),
        Row::Error { .. } => None,
    }
}

/// One folder's entries, sorted, with `.git` left out. Inside an ignored
/// folder everything is ignored; otherwise Git says what is.
pub(crate) fn read_entries(
    root: &Path,
    folder: &Path,
    folder_ignored: bool,
) -> std::io::Result<Vec<Entry>> {
    let mut entries = Vec::new();
    for item in fs::read_dir(root.join(folder))? {
        let item = item?;
        let name = item.file_name();
        if name == ".git" {
            continue;
        }
        let file_type = item.file_type()?;
        let kind = if file_type.is_symlink() {
            Kind::Link {
                to_dir: fs::metadata(item.path()).is_ok_and(|m| m.is_dir()),
            }
        } else if file_type.is_dir() {
            Kind::Dir
        } else {
            Kind::File
        };
        entries.push(Entry {
            name: name.to_string_lossy().into_owned(),
            path: folder.join(&name),
            kind,
            ignored: folder_ignored,
        });
    }
    if !folder_ignored && !entries.is_empty() {
        let paths: Vec<PathBuf> = entries.iter().map(|e| e.path.clone()).collect();
        // Without Git's answer, nothing is dimmed.
        if let Ok(ignored) = git::ignored(root, &paths) {
            for entry in &mut entries {
                entry.ignored = ignored.contains(&entry.path);
            }
        }
    }
    sort(&mut entries);
    Ok(entries)
}

/// Folders first, then by name as people read it: case doesn't matter and
/// numbers go in order, so `file2` comes before `file10`.
/// A row of a tree, as FILES and CHANGES both draw it: its height, its
/// indent for `depth`, and one faint guide line per level.
pub fn tree_row(id: impl Into<gpui::ElementId>, depth: usize) -> gpui::Stateful<gpui::Div> {
    const INDENT: f32 = 12.;
    const LEFT: f32 = 10.;
    let guides = (0..depth).map(|level| {
        div()
            .absolute()
            .top_0()
            .bottom_0()
            .left(px(LEFT + 5. + level as f32 * INDENT))
            .w(px(1.))
            .bg(theme::border())
    });
    div()
        .id(id.into())
        .w_full()
        .relative()
        .h(px(22.))
        .flex()
        .items_center()
        .gap_1()
        .pl(px(LEFT + depth as f32 * INDENT))
        .pr_2()
        .whitespace_nowrap()
        .children(guides)
}

/// A folder row's chevron, open or closed; `None` keeps the same room on a
/// file's row, so names line up.
pub fn tree_chevron(expanded: Option<bool>) -> gpui::Div {
    let arrow = expanded.map(|open| {
        if open {
            Icon::ChevronDown
        } else {
            Icon::ChevronRight
        }
    });
    div()
        .w(px(12.))
        .flex_none()
        .children(arrow.map(|arrow| arrow.sized(px(12.), theme::muted())))
}

fn sort(entries: &mut [Entry]) {
    entries.sort_by_cached_key(|e| SortKey::new(e.kind.is_dir(), &e.name));
}

/// How both trees order a folder's entries: folders first, then names in
/// natural order (`file9` before `file10`), ignoring case unless that's all
/// that differs. Made once per entry, since sorting compares each many times.
#[derive(PartialEq, Eq)]
pub struct SortKey {
    file: bool,
    lower: String,
    name: String,
}

impl SortKey {
    pub fn new(folder: bool, name: &str) -> Self {
        Self {
            file: !folder,
            lower: name.to_lowercase(),
            name: name.to_string(),
        }
    }
}

impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.file
            .cmp(&other.file)
            .then_with(|| alphanumeric_sort::compare_str(&self.lower, &other.lower))
            .then_with(|| self.name.cmp(&other.name))
    }
}

impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// The open folders as rows, depth first. An open folder not read yet shows
/// nothing below it until it is.
fn flatten(folders: &HashMap<PathBuf, Folder>, expanded: &BTreeSet<PathBuf>) -> Vec<Row> {
    fn walk(
        folder: &Path,
        depth: usize,
        folders: &HashMap<PathBuf, Folder>,
        expanded: &BTreeSet<PathBuf>,
        rows: &mut Vec<Row>,
    ) {
        match folders.get(folder) {
            None => {}
            Some(Folder::Failed(message)) => rows.push(Row::Error {
                depth,
                message: message.clone(),
            }),
            Some(Folder::Loaded(entries)) => {
                for entry in entries {
                    let open = entry.kind.is_dir() && expanded.contains(&entry.path);
                    rows.push(Row::Entry {
                        depth,
                        entry: entry.clone(),
                        expanded: open,
                    });
                    if open {
                        walk(&entry.path, depth + 1, folders, expanded, rows);
                    }
                }
            }
        }
    }
    let mut rows = Vec::new();
    walk(Path::new(""), 0, folders, expanded, &mut rows);
    rows
}

/// A folder takes the status of the changes inside it when they agree, and
/// shows as modified when they're mixed.
fn roll_up(statuses: &BTreeMap<PathBuf, FileStatus>) -> HashMap<PathBuf, FileStatus> {
    let merge = |a: FileStatus, b: FileStatus| match (a, b) {
        _ if a == b => a,
        (FileStatus::Added | FileStatus::Untracked, FileStatus::Added | FileStatus::Untracked) => {
            FileStatus::Added
        }
        _ => FileStatus::Modified,
    };
    let mut folders: HashMap<PathBuf, FileStatus> = HashMap::new();
    for (path, &status) in statuses {
        for folder in path.ancestors().skip(1) {
            if folder.as_os_str().is_empty() {
                break;
            }
            folders
                .entry(folder.to_path_buf())
                .and_modify(|s| *s = merge(*s, status))
                .or_insert(status);
        }
    }
    folders
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(path: &str, kind: Kind) -> Entry {
        Entry {
            name: Path::new(path)
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            path: PathBuf::from(path),
            kind,
            ignored: false,
        }
    }

    #[test]
    fn folders_first_then_names_as_people_read_them() {
        let mut entries: Vec<Entry> = [
            ("file10.rs", Kind::File),
            ("File2.rs", Kind::File),
            ("file1.rs", Kind::File),
            ("zeta", Kind::Dir),
            ("Alpha", Kind::Dir),
            ("linked", Kind::Link { to_dir: true }),
            ("README.md", Kind::File),
            ("a.txt", Kind::Link { to_dir: false }),
        ]
        .into_iter()
        .map(|(name, kind)| entry(name, kind))
        .collect();
        sort(&mut entries);
        let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "Alpha",
                "linked",
                "zeta",
                "a.txt",
                "file1.rs",
                "File2.rs",
                "file10.rs",
                "README.md"
            ]
        );
    }

    #[test]
    fn only_open_folders_are_flattened() {
        let folders = HashMap::from([
            (
                PathBuf::new(),
                Folder::Loaded(vec![
                    entry("src", Kind::Dir),
                    entry("docs", Kind::Dir),
                    entry("a.txt", Kind::File),
                ]),
            ),
            (
                PathBuf::from("src"),
                Folder::Loaded(vec![
                    entry("src/lib", Kind::Dir),
                    entry("src/main.rs", Kind::File),
                ]),
            ),
            (
                PathBuf::from("src/lib"),
                Folder::Failed("Can't read this folder".into()),
            ),
            // Read once, then closed: kept, but not drawn.
            (
                PathBuf::from("docs"),
                Folder::Loaded(vec![entry("docs/x.md", Kind::File)]),
            ),
        ]);
        let expanded = BTreeSet::from([
            PathBuf::new(),
            PathBuf::from("src"),
            PathBuf::from("src/lib"),
        ]);
        let rows: Vec<(usize, String)> = flatten(&folders, &expanded)
            .iter()
            .map(|row| match row {
                Row::Entry { depth, entry, .. } => (*depth, entry.path.display().to_string()),
                Row::Error { depth, message } => (*depth, message.to_string()),
            })
            .collect();
        let expected: Vec<(usize, String)> = [
            (0, "src"),
            (1, "src/lib"),
            (2, "Can't read this folder"),
            (1, "src/main.rs"),
            (0, "docs"),
            (0, "a.txt"),
        ]
        .into_iter()
        .map(|(d, p)| (d, p.to_string()))
        .collect();
        assert_eq!(rows, expected);
    }

    #[test]
    fn folders_take_the_status_of_what_changed_inside() {
        let statuses = BTreeMap::from([
            (PathBuf::from("src/new/a.rs"), FileStatus::Untracked),
            (PathBuf::from("src/new/b.rs"), FileStatus::Added),
            (PathBuf::from("src/old.rs"), FileStatus::Deleted),
            (PathBuf::from("docs/x.md"), FileStatus::Modified),
            (PathBuf::from("top.txt"), FileStatus::Modified),
        ]);
        let folders = roll_up(&statuses);
        assert_eq!(folders[Path::new("src/new")], FileStatus::Added);
        assert_eq!(folders[Path::new("src")], FileStatus::Modified);
        assert_eq!(folders[Path::new("docs")], FileStatus::Modified);
        assert_eq!(folders.len(), 3);
    }

    #[test]
    fn reads_a_folder_with_git_s_ignore_rules() {
        let (_dir, repo) = crate::git::tests::repo();
        fs::write(repo.join(".gitignore"), "target/\n").unwrap();
        fs::create_dir_all(repo.join("target/debug")).unwrap();
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/main.rs"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&repo, repo.join("loop")).unwrap();
        let entries = read_entries(&repo, Path::new(""), false).unwrap();
        let summary: Vec<_> = entries
            .iter()
            .map(|e| (e.name.as_str(), e.kind.is_dir(), e.ignored))
            .collect();
        let mut expected = vec![("src", true, false), ("target", true, true)];
        if cfg!(unix) {
            expected.insert(0, ("loop", true, false));
        }
        expected.extend([(".gitignore", false, false), ("README.md", false, false)]);
        assert_eq!(summary, expected);
        // Inside an ignored folder, Git isn't asked.
        let inside = read_entries(&repo, Path::new("target"), true).unwrap();
        assert!(inside.iter().all(|e| e.ignored));
    }
}
