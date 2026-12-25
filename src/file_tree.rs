//! The right sidebar's file tree: the selected worktree's files, read one
//! folder at a time as folders are opened, so a repository with a huge
//! `node_modules` costs nothing until someone opens it.
//!
//! - `folders`: what each opened folder held when last read. The file
//!   watcher re-reads only the folders that changed.
//! - `expanded`: which folders are open, kept while the worktree's session
//!   lives, across switching worktrees.
//! - `rows`: the open folders flattened into what's drawn, rebuilt before
//!   the next frame when either of the above changes, so a hundred folders
//!   read at once rebuild them once. Only the rows on screen are drawn.
//!
//! A folder that changes while closed is marked stale and read again when
//! it's next opened, and at most [`READS_AT_ONCE`] folders are read at a
//! time, so a reload of a big tree doesn't start a flood of Git processes.
//!
//! Several entries can be selected ([`Selection`]): Cmd-click (Ctrl-click
//! elsewhere) adds or removes one, and Shift-click or Shift with an arrow
//! takes a range. Copy, Delete and a drag take them all; what needs one
//! entry, such as Paste's folder, uses the one picked last.
//!
//! Copy puts the paths on the clipboard as text, so pasting into a terminal
//! types them, with the paths attached for Heatblast; Paste takes those, or
//! files copied in Finder or Explorer, and copies them into the selected
//! folder (`paste.rs`).
//!
//! Rows dragged onto a folder, a file in it, or the empty space below for
//! the top, are moved there. The folder they'd go in is tinted, contents
//! and all, and a closed one held over opens. Only this worktree's own
//! files are taken. Escape ends the drag, and a click that slips onto the
//! next row isn't one ([`DRAG_MEANT`]).
//!
//! New File, New Folder and Rename are typed in place, as in VS Code and
//! Zed: a row with a name field opens at the top of the folder, or the
//! row's own name becomes one. Only the name is typed, so the folder it
//! goes in can't be changed by accident; `a/b.md` still makes `a` inside
//! it. What's wrong with a name (taken, `..`) is said in a row under it as
//! it's typed. Enter makes it, Esc gives up, and clicking away makes it as
//! well, unless it's empty or wrong. The tree only says what to make; the
//! workspace does it (`file_ops.rs`), moves tabs along, and reports back
//! with [`FileTree::edit_finished`].
//!
//! What's made goes in the selected folder, or the selected file's, or the
//! top when nothing is selected; clicking empty space below the rows
//! selects nothing. Delete asks the workspace, which owns the prompt.
//!
//! Ignore rules come from Git itself (`git::ignored`), so they match `git
//! status` exactly. Symbolic links are shown and marked but never followed
//! on their own, so a link loop can't hang the tree.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    App, Bounds, ClickEvent, ClipboardEntry, ClipboardItem, Context, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, KeyBinding, MouseButton, MouseDownEvent, Pixels, Point,
    ScrollStrategy, SharedString, Subscription, Task, UniformListScrollHandle, Window, actions,
    div, prelude::*, px, uniform_list,
};
use gpui_base::ElementExt as _;
use gpui_component::menu::ContextMenuExt as _;
use serde::{Deserialize, Serialize};

use crate::diff::FileStatus;
use crate::file_icons;
use crate::file_ops::Renamed;
use crate::git;
use crate::icons::Icon;
use crate::text_input::{TextInput, TextInputEvent};
use crate::theme;

actions!(
    file_tree,
    [
        SelectPrevious,
        SelectNext,
        ExtendPrevious,
        ExtendNext,
        Collapse,
        Expand,
        Activate,
        Copy,
        Paste,
        NewFile,
        NewFolder,
        Rename,
        Delete
    ]
);

pub fn key_bindings() -> Vec<KeyBinding> {
    let context = Some("FileTree");
    vec![
        KeyBinding::new("up", SelectPrevious, context),
        KeyBinding::new("down", SelectNext, context),
        KeyBinding::new("shift-up", ExtendPrevious, context),
        KeyBinding::new("shift-down", ExtendNext, context),
        KeyBinding::new("left", Collapse, context),
        KeyBinding::new("right", Expand, context),
        // As in Finder and VS Code on a Mac, Enter renames and Cmd-Down
        // opens; elsewhere, as in VS Code there, Enter opens.
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-down"
            } else {
                "enter"
            },
            Activate,
            context,
        ),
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
        // F2 as in VS Code, on every system.
        KeyBinding::new("f2", Rename, context),
        #[cfg(target_os = "macos")]
        KeyBinding::new("enter", Rename, context),
        KeyBinding::new(
            if cfg!(target_os = "macos") {
                "cmd-backspace"
            } else {
                "delete"
            },
            Delete,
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

/// What's being dragged from a tree: one row, or everything selected.
/// Terminals type the paths; a folder of the same tree takes the files.
pub struct DraggedFile {
    /// The worktree they're in.
    root: PathBuf,
    /// What's dragged, as [`Selection::paths`] gives it. Set when the drag
    /// starts, so drawing the rows doesn't list a big selection each time.
    paths: OnceCell<Rc<[PathBuf]>>,
    /// Ends the drag on Escape. Dropped with the drag, so Escape is only
    /// taken while there's one.
    escape: OnceCell<Subscription>,
}

impl DraggedFile {
    pub fn full_paths(&self) -> Vec<PathBuf> {
        let paths = self.paths.get().into_iter().flat_map(|paths| paths.iter());
        paths.map(|path| self.root.join(path)).collect()
    }
}

/// The rows selected.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Selection {
    /// The one picked last, which the arrow keys move from.
    lead: Option<PathBuf>,
    /// The others.
    others: BTreeSet<PathBuf>,
    /// Where a range starts, if not at `lead`.
    anchor: Option<PathBuf>,
}

impl Selection {
    fn only(path: PathBuf) -> Self {
        Self {
            lead: Some(path),
            ..Self::default()
        }
    }

    fn contains(&self, path: &Path) -> bool {
        self.lead.as_deref() == Some(path) || self.others.contains(path)
    }

    /// Adds `path`, or removes it if it's there.
    fn toggle(&mut self, path: PathBuf) {
        if self.lead.as_ref() == Some(&path) {
            self.lead = self.others.pop_last();
        } else if !self.others.remove(&path) {
            self.others.extend(self.lead.replace(path.clone()));
        }
        self.anchor = Some(path);
    }

    /// Lets go of what `keep` says no to.
    fn retain(&mut self, keep: impl Fn(&PathBuf) -> bool) {
        self.others.retain(&keep);
        if self.lead.as_ref().is_some_and(|lead| !keep(lead)) {
            self.lead = self.others.pop_last();
        }
    }

    /// Makes `path` the one picked last, if it's one of them. A range still
    /// starts where it would have.
    fn pick(&mut self, path: &Path) {
        if let Some(path) = self.others.take(path) {
            let lead = self.lead.replace(path);
            self.anchor = self.anchor.take().or_else(|| lead.clone());
            self.others.extend(lead);
        }
    }

    /// All of them, by path, without what's inside a folder that's
    /// selected too: it goes where the folder goes. That's so for a linked
    /// folder as well, though what's in it stays behind when the link goes:
    /// a range over an open link takes in all it shows, and trashing that
    /// would empty the folder it points to.
    fn paths(&self) -> Vec<PathBuf> {
        let all: BTreeSet<&PathBuf> = self.others.iter().chain(&self.lead).collect();
        let mut paths: Vec<PathBuf> = Vec::new();
        for path in all {
            // In order of path, a folder comes right before what's in it.
            if !paths.last().is_some_and(|last| path.starts_with(last)) {
                paths.push(path.clone());
            }
        }
        paths
    }
}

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
    /// Shared with the rows drawn from them, which are made again on
    /// every change, so making them doesn't copy every name and path.
    Loaded(Vec<Rc<Entry>>),
    Failed(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Row {
    Entry {
        depth: usize,
        entry: Rc<Entry>,
        expanded: bool,
    },
    /// A folder that couldn't be read, shown in its place.
    Error { depth: usize, message: SharedString },
    /// The name field of a new file or folder, at the top of its folder.
    /// A renamed entry keeps its own row, drawn as the field.
    Edit { depth: usize },
    /// What's wrong with the name being typed, under its field.
    EditError { depth: usize, message: SharedString },
}

pub enum TreeEvent {
    /// A file was clicked: open it in an editor. A single click leaves the
    /// keyboard in the tree, as in VS Code, so the file can still be
    /// renamed or deleted from it; a double click or the keyboard gives it
    /// to the editor (`focus`).
    Open { path: PathBuf, focus: bool },
    /// Pasting failed, with what to tell the user.
    Failed(String),
    /// A name was typed for a new file or folder: make it at `path`.
    Create { kind: NewEntry, path: PathBuf },
    /// A new name was typed: rename `from` to `to`.
    Rename { from: PathBuf, to: PathBuf },
    /// Delete was asked for: ask first, then move these to the Trash.
    Delete(Vec<PathBuf>),
    /// These were dropped on `folder`, empty for the top: move them in.
    Move {
        paths: Vec<PathBuf>,
        folder: PathBuf,
    },
}

/// What New File and New Folder make.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NewEntry {
    File,
    Folder,
}

/// A name being typed in the tree.
struct Edit {
    action: EditAction,
    /// The folder the name goes in, relative; empty for the top.
    folder: PathBuf,
    input: Entity<TextInput>,
    /// The text the field started with: a rename left as it was does
    /// nothing. Compared as text, since a name that isn't UTF-8 (possible
    /// on Linux) is shown with �, and one with a control character is
    /// shown without it, and either would otherwise be renamed to that.
    original: String,
    /// What's wrong with the name as typed, said under it.
    error: Option<SharedString>,
    /// Sent to the workspace, which hasn't answered yet.
    busy: bool,
    /// To show it once, when it opens.
    scroll_to: bool,
    _subscriptions: [Subscription; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum EditAction {
    New(NewEntry),
    /// Renames this, relative to the worktree.
    Rename(PathBuf),
}

pub struct FileTree {
    root: PathBuf,
    focus_handle: FocusHandle,
    folders: HashMap<PathBuf, Folder>,
    expanded: BTreeSet<PathBuf>,
    selection: Selection,
    /// The selection as a mouse press found it, for the row pressed to put
    /// back if the press may be the start of dragging it.
    before_press: Option<Selection>,
    /// Where the mouse was pressed, until it has been [`DRAG_MEANT`] away.
    pressed_at: Option<Point<Pixels>>,
    /// What's being dragged out of this tree, while it is.
    dragging: Option<Rc<[PathBuf]>>,
    /// The folder a drag would drop into, drawn tinted.
    drop_folder: Option<PathBuf>,
    /// The same while a frame is laid out: the tree says the top, then the
    /// row under the mouse, if there's one, says its folder.
    drop_folder_next: Option<PathBuf>,
    /// Opens the folder held over, unless the mouse leaves it first.
    opening: Option<Task<()>>,
    rows: Rc<Vec<Row>>,
    scroll: UniformListScrollHandle,
    statuses: Arc<BTreeMap<PathBuf, FileStatus>>,
    folder_statuses: HashMap<PathBuf, FileStatus>,
    /// Folders being read, those to read again when that finishes, those
    /// waiting for a turn, and those closed since they changed.
    reading: HashSet<PathBuf>,
    read_again: HashSet<PathBuf>,
    waiting: VecDeque<PathBuf>,
    stale: HashSet<PathBuf>,
    /// Whether `rows` needs rebuilding.
    rows_stale: bool,
    /// What to select once all their rows appear: files just pasted or
    /// moved.
    select_when_shown: Vec<PathBuf>,
    /// A name being typed for New File, New Folder or Rename.
    edit: Option<Edit>,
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
            selection: Selection::default(),
            before_press: None,
            pressed_at: None,
            dragging: None,
            drop_folder: None,
            drop_folder_next: None,
            opening: None,
            rows: Rc::default(),
            scroll: UniformListScrollHandle::new(),
            statuses: Arc::default(),
            folder_statuses: HashMap::new(),
            reading: HashSet::new(),
            read_again: HashSet::new(),
            waiting: VecDeque::new(),
            stale: HashSet::new(),
            rows_stale: false,
            select_when_shown: Vec::new(),
            edit: None,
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

    /// Re-reads the folders that `paths` (relative) are in: now if they're
    /// open, when next opened if not.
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
            // One being read for the first time has no listing yet, but what
            // it reads may already be out of date.
            if self.folders.contains_key(&folder) || self.reading.contains(&folder) {
                self.refresh_folder(folder, cx);
            }
        }
    }

    /// Re-reads every folder read before: the open ones now, the others
    /// when next opened. For when ignore rules change, or changes may have
    /// been missed.
    pub fn reload_all(&mut self, cx: &mut Context<Self>) {
        let folders: Vec<PathBuf> = self.folders.keys().cloned().collect();
        for folder in folders {
            self.refresh_folder(folder, cx);
        }
    }

    /// Whether `folder`'s entries are drawn: it and every folder above it
    /// are open.
    fn shown(&self, folder: &Path) -> bool {
        folder
            .ancestors()
            .all(|a| a.as_os_str().is_empty() || self.expanded.contains(a))
    }

    fn refresh_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        if self.shown(&folder) {
            self.read_folder(folder, cx);
        } else {
            self.stale.insert(folder);
        }
    }

    /// Reads `folder` and every open folder below it that's out of date or
    /// was never read, as when it's opened.
    fn read_shown(&mut self, folder: &Path, cx: &mut Context<Self>) {
        let below: Vec<PathBuf> = std::iter::once(folder.to_path_buf())
            .chain(
                self.expanded
                    .iter()
                    .filter(|f| f.starts_with(folder) && f.as_path() != folder)
                    .cloned(),
            )
            .filter(|f| self.shown(f))
            .collect();
        for path in below {
            if self.stale.remove(&path) || !self.folders.contains_key(&path) {
                self.read_folder(path, cx);
            }
        }
    }

    fn read_folder(&mut self, folder: PathBuf, cx: &mut Context<Self>) {
        self.stale.remove(&folder);
        if self.reading.contains(&folder) {
            self.read_again.insert(folder);
            return;
        }
        if self.reading.len() >= READS_AT_ONCE {
            if !self.waiting.contains(&folder) {
                self.waiting.push_back(folder);
            }
            return;
        }
        self.reading.insert(folder.clone());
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
                        // A folder read while its parent was thought ignored, or
                        // not, was read with the wrong rules.
                        let flipped: Vec<PathBuf> = match this.folders.get(&folder) {
                            Some(Folder::Loaded(old)) => {
                                let ignored: HashMap<&Path, bool> = old
                                    .iter()
                                    .filter(|entry| {
                                        this.folders.contains_key(&entry.path)
                                            || this.reading.contains(&entry.path)
                                    })
                                    .map(|entry| (entry.path.as_path(), entry.ignored))
                                    .collect();
                                entries
                                    .iter()
                                    .filter(|new| {
                                        ignored
                                            .get(new.path.as_path())
                                            .is_some_and(|was| *was != new.ignored)
                                    })
                                    .map(|entry| entry.path.clone())
                                    .collect()
                            }
                            _ => Vec::new(),
                        };
                        let entries = entries.into_iter().map(Rc::new).collect();
                        this.folders.insert(folder.clone(), Folder::Loaded(entries));
                        for path in flipped {
                            this.refresh_folder(path, cx);
                        }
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
                while this.reading.len() < READS_AT_ONCE
                    && let Some(next) = this.waiting.pop_front()
                {
                    this.read_folder(next, cx);
                }
                this.rows_stale = true;
                cx.notify();
            });
        })
        .detach();
    }

    /// Rebuilds the rows if they're out of date.
    fn sync_rows(&mut self) {
        if !std::mem::take(&mut self.rows_stale) {
            return;
        }
        let mut rows = flatten(&self.folders, &self.expanded);
        self.place_edit(&mut rows);
        self.rows = Rc::new(rows);
        let wanted = &self.select_when_shown;
        if self.selection == Selection::default() && wanted.is_empty() {
            return;
        }
        let shown: HashSet<&PathBuf> = self.rows.iter().filter_map(row_path).collect();
        if !wanted.is_empty() && wanted.iter().all(|path| shown.contains(path)) {
            let mut wanted = std::mem::take(&mut self.select_when_shown).into_iter();
            self.selection = Selection {
                lead: wanted.next(),
                others: wanted.collect(),
                anchor: None,
            };
            if let Some(ix) = self.selected_index() {
                self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            }
        }
        // Keep the selection, unless what was selected is gone.
        self.selection.retain(|path| shown.contains(path));
    }

    fn entry(&self, path: &Path) -> Option<&Entry> {
        let parent = path.parent()?;
        match self.folders.get(parent)? {
            Folder::Loaded(entries) => entries.iter().find(|e| e.path == path).map(Rc::as_ref),
            Folder::Failed(_) => None,
        }
    }

    pub fn toggle(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.expanded.remove(path) {
            self.expanded.insert(path.to_path_buf());
            self.read_shown(path, cx);
        }
        self.rows_stale = true;
        cx.notify();
    }

    /// What a click does: folders open and close, files open in an editor,
    /// which takes the keyboard if `focus`.
    pub fn activate(&mut self, path: &Path, focus: bool, cx: &mut Context<Self>) {
        let Some(entry) = self.entry(path).cloned() else {
            return;
        };
        self.selection = Selection::only(path.to_path_buf());
        if entry.kind.is_dir() {
            self.toggle(path, cx);
        } else {
            cx.emit(TreeEvent::Open {
                path: path.to_path_buf(),
                focus,
            });
        }
        cx.notify();
    }

    /// Copy: the selected entries' full paths, as text and for Paste. They
    /// share a line, as a new line pasted into a terminal could be Enter.
    fn copy(&mut self, cx: &mut Context<Self>) {
        let files: Vec<PathBuf> = self
            .selection
            .paths()
            .iter()
            .map(|path| self.root.join(path))
            .collect();
        if files.is_empty() {
            return;
        }
        let text = files
            .iter()
            .map(|file| file.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        // The attached paths are JSON, which can't hold a name that isn't
        // UTF-8 (possible on Linux): such a file is copied as text alone.
        cx.write_to_clipboard(if files.iter().all(|file| file.to_str().is_some()) {
            ClipboardItem::new_string_with_json_metadata(
                text,
                CopiedFiles {
                    heatblast_files: files,
                },
            )
        } else {
            ClipboardItem::new_string(text)
        });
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
        let folder = self.target_folder();
        let root = self.root.clone();
        cx.spawn(async move |this, cx| {
            let destination = folder.clone();
            let (created, error) = cx
                .background_spawn(async move {
                    match crate::paths::worktree_folder(&root, &destination) {
                        Ok(into) => crate::paste::paste_into(&sources, &into),
                        Err(error) => (Vec::new(), Some(error)),
                    }
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(first) = created.first().and_then(|p| p.file_name()) {
                    this.reveal(&folder.join(first), cx);
                }
                if let Some(error) = error {
                    cx.emit(TreeEvent::Failed(format!("{error:#}")));
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Where Paste, New File and New Folder put things: the selected
    /// folder, or the selected file's folder, or the top.
    pub fn target_folder(&self) -> PathBuf {
        match &self.selection.lead {
            Some(path) if self.entry(path).is_some_and(|e| e.kind.is_dir()) => path.clone(),
            Some(path) => path.parent().map(Path::to_path_buf).unwrap_or_default(),
            None => PathBuf::new(),
        }
    }

    /// Shows `path`, just made or renamed: opens the folders above it,
    /// reads them now rather than when the watcher gets to it, and
    /// selects it once it's there.
    pub fn reveal(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.reveal_all(vec![path.to_path_buf()], cx);
    }

    fn reveal_all(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let folders: BTreeSet<PathBuf> = paths
            .iter()
            .flat_map(|path| path.ancestors().skip(1).map(Path::to_path_buf))
            .collect();
        self.expanded.extend(folders.iter().cloned());
        for folder in folders.into_iter().rev() {
            self.read_folder(folder, cx);
        }
        self.select_when_shown = paths;
        self.rows_stale = true;
        cx.notify();
    }

    /// The workspace's answer to [`TreeEvent::Move`]: what moved, shown
    /// selected in its new place.
    pub fn moved(&mut self, moved: &[Renamed], cx: &mut Context<Self>) {
        if moved.is_empty() {
            return;
        }
        // Where they were is read now too, so they aren't seen twice.
        let left: Vec<PathBuf> = moved.iter().map(|done| done.from.clone()).collect();
        self.files_changed(&left, cx);
        self.reveal_all(moved.iter().map(|done| done.to.clone()).collect(), cx);
    }

    /// Whether the keyboard is in the tree, or its name field.
    pub fn contains_focus(&self, window: &Window, cx: &App) -> bool {
        self.focus_handle.contains_focused(window, cx)
    }

    /// New File or New Folder: a name field at the top of the folder
    /// [`Self::target_folder`] picks, opened if it's closed.
    pub fn start_new(&mut self, kind: NewEntry, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.target_folder();
        for open in folder.ancestors() {
            self.expanded.insert(open.to_path_buf());
        }
        self.read_shown(&folder, cx);
        self.start_edit(EditAction::New(kind), folder, "", |_| 0..0, window, cx);
    }

    /// Rename: the selected entry's name becomes a field, with the name
    /// picked but not the extension, so typing replaces the name only. With
    /// several selected it does nothing.
    pub fn start_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let lead = self.selection.lead.as_ref();
        let Some(entry) = lead.and_then(|p| self.entry(p)).cloned() else {
            return;
        };
        if !self.selection.others.is_empty() {
            return;
        }
        let is_dir = entry.kind.is_dir();
        let folder = entry
            .path
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_default();
        self.start_edit(
            EditAction::Rename(entry.path),
            folder,
            &entry.name,
            // Measured on the field's text, not the raw name: the field
            // drops control characters, which would shift every offset.
            // `.env` is all name; `main.rs` keeps `.rs`.
            |text| match text.rfind('.') {
                Some(dot) if dot > 0 && !is_dir => 0..dot,
                _ => 0..text.len(),
            },
            window,
            cx,
        );
    }

    fn start_edit(
        &mut self,
        action: EditAction,
        folder: PathBuf,
        text: &str,
        pick: impl FnOnce(&str) -> Range<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One being made can't be given up: its answer is on the way.
        if self.edit.as_ref().is_some_and(|edit| edit.busy) {
            return;
        }
        let input = cx.new(|cx| {
            let mut input = TextInput::new("", cx).compact();
            input.set_text(text, cx);
            input.select(pick(input.text()), cx);
            input
        });
        // What the field shows, which is what a rename compares with: a
        // name with a Tab in it shows without, and Enter without typing
        // must leave it alone rather than rename it to that.
        let original = input.read(cx).text().to_string();
        let focus = input.read(cx).focus_handle(cx);
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Submit => this.commit(window, cx),
            TextInputEvent::Cancel => {
                this.cancel_edit(cx);
                window.focus(&this.focus_handle, cx);
            }
            TextInputEvent::Changed => this.check_edit(cx),
        });
        // As in VS Code, clicking away keeps what was typed, if it'll do.
        // Switching to another app isn't clicking away: GPUI says focus
        // left then too, and the field has it again on coming back.
        let blur = cx.on_blur(&focus, window, |this, window, cx| {
            let Some(edit) = &this.edit else { return };
            if edit.busy || !window.is_window_active() {
                return;
            }
            if edit.error.is_some() || matches!(this.typed(cx), Ok(None)) {
                this.cancel_edit(cx);
            } else {
                this.commit(window, cx);
            }
        });
        self.edit = Some(Edit {
            action,
            folder,
            input,
            original,
            error: None,
            busy: false,
            scroll_to: true,
            _subscriptions: [events, blur],
        });
        window.focus(&focus, cx);
        self.rows_stale = true;
        cx.notify();
    }

    fn cancel_edit(&mut self, cx: &mut Context<Self>) {
        if self.edit.take().is_some() {
            self.rows_stale = true;
            cx.notify();
        }
    }

    /// The path the name typed gives, relative to the worktree: `None`
    /// when nothing's typed, or a rename keeps the name it has.
    fn typed(&self, cx: &App) -> Result<Option<PathBuf>, SharedString> {
        let Some(edit) = &self.edit else {
            return Ok(None);
        };
        let text = edit.input.read(cx).text();
        let unchanged = matches!(edit.action, EditAction::Rename(_)) && text == edit.original;
        if text.trim().is_empty() || unchanged {
            return Ok(None);
        }
        let name = crate::file_ops::parse(text).map_err(SharedString::from)?;
        let path = edit.folder.join(&name);
        if let EditAction::Rename(from) = &edit.action
            && *from == path
        {
            return Ok(None);
        }
        // What the folder holds says, without asking the disk, whether the
        // name is taken; the workspace's make or rename checks again.
        let first = name.components().next().map(|c| c.as_os_str());
        let existing = match self.folders.get(&edit.folder) {
            Some(Folder::Loaded(entries)) => entries
                .iter()
                .find(|e| Some(e.path.file_name().unwrap_or_default()) == first),
            _ => None,
        };
        match existing {
            Some(entry) if name.components().count() == 1 => {
                Err(format!("{} already exists here.", entry.name).into())
            }
            Some(entry) if !entry.kind.is_dir() => {
                Err(format!("{} is a file, so nothing can go in it.", entry.name).into())
            }
            _ => Ok(Some(path)),
        }
    }

    /// Says, as it's typed, what's wrong with the name.
    fn check_edit(&mut self, cx: &mut Context<Self>) {
        let error = self.typed(cx).err();
        let Some(edit) = &mut self.edit else { return };
        if edit.error != error {
            edit.input
                .update(cx, |input, cx| input.set_invalid(error.is_some(), cx));
            edit.error = error;
            self.rows_stale = true;
        }
        cx.notify();
    }

    /// Enter: asks the workspace to make or rename it. Nothing typed, or a
    /// rename to the same name, just closes the field.
    fn commit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.edit.as_ref().is_none_or(|edit| edit.busy) {
            return;
        }
        let path = match self.typed(cx) {
            Ok(Some(path)) => path,
            Ok(None) => {
                self.cancel_edit(cx);
                window.focus(&self.focus_handle, cx);
                return;
            }
            Err(_) => return,
        };
        let Some(edit) = &mut self.edit else { return };
        edit.busy = true;
        cx.emit(match &edit.action {
            EditAction::New(kind) => TreeEvent::Create { kind: *kind, path },
            EditAction::Rename(from) => TreeEvent::Rename {
                from: from.clone(),
                to: path,
            },
        });
        cx.notify();
    }

    /// The workspace's answer to [`TreeEvent::Create`] or
    /// [`TreeEvent::Rename`]: what it made, shown selected, or why it
    /// couldn't, said under the field to fix it. If the field was clicked
    /// away from, there's none to fix: the reason goes to the workspace.
    pub fn edit_finished(
        &mut self,
        result: Result<PathBuf, String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match result {
            Ok(path) => {
                self.cancel_edit(cx);
                self.reveal(&path, cx);
            }
            Err(error) => {
                let focused = self
                    .edit
                    .as_ref()
                    .is_some_and(|edit| edit.input.read(cx).focus_handle(cx).is_focused(window));
                match &mut self.edit {
                    Some(edit) if focused => {
                        edit.busy = false;
                        edit.input
                            .update(cx, |input, cx| input.set_invalid(true, cx));
                        edit.error = Some(error.into());
                        self.rows_stale = true;
                        cx.notify();
                    }
                    _ => {
                        self.cancel_edit(cx);
                        cx.emit(TreeEvent::Failed(error));
                    }
                }
            }
        }
    }

    /// Puts the name field's rows among `rows`: a new entry's at the top
    /// of its folder, a rename's error under the row renamed. A field whose
    /// folder or entry has gone goes too.
    fn place_edit(&mut self, rows: &mut Vec<Row>) {
        let Some(edit) = &mut self.edit else { return };
        let at = match &edit.action {
            EditAction::New(_) if edit.folder.as_os_str().is_empty() => Some((0, 0)),
            EditAction::New(_) => rows
                .iter()
                .position(|row| row_path(row) == Some(&edit.folder))
                .map(|ix| (ix + 1, row_depth(&rows[ix]) + 1)),
            EditAction::Rename(from) => rows
                .iter()
                .position(|row| row_path(row) == Some(from))
                .map(|ix| (ix, row_depth(&rows[ix]))),
        };
        let Some((mut ix, depth)) = at else {
            if !edit.busy {
                self.edit = None;
            }
            return;
        };
        if matches!(edit.action, EditAction::New(_)) {
            rows.insert(ix, Row::Edit { depth });
        }
        if std::mem::take(&mut edit.scroll_to) {
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        }
        if let Some(message) = &edit.error {
            ix += 1;
            rows.insert(
                ix,
                Row::EditError {
                    depth,
                    message: message.clone(),
                },
            );
        }
    }

    /// The name field's row: the icon of what's typed, and the field.
    fn render_edit(&self, ix: usize, depth: usize, cx: &App) -> gpui::AnyElement {
        let Some(edit) = &self.edit else {
            return div().into_any_element();
        };
        let folder = match &edit.action {
            EditAction::New(kind) => *kind == NewEntry::Folder,
            EditAction::Rename(path) => self.entry(path).is_some_and(|e| e.kind.is_dir()),
        };
        let typed = edit.folder.join(edit.input.read(cx).text().trim());
        tree_row(("tree-edit", ix), depth)
            .child(tree_chevron(folder.then_some(false)))
            .child(if folder {
                file_icons::folder_icon(&typed, false)
            } else {
                file_icons::file_icon(&typed)
            })
            .child(edit.input.clone())
            .into_any_element()
    }

    fn index_of(&self, path: &Path) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| row_path(row).is_some_and(|p| p == path))
    }

    fn selected_index(&self) -> Option<usize> {
        self.index_of(self.selection.lead.as_ref()?)
    }

    fn select_index(&mut self, ix: usize, cx: &mut Context<Self>) {
        self.sync_rows();
        if let Some(path) = self.rows.get(ix).and_then(row_path) {
            self.selection = Selection::only(path.clone());
            self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
            cx.notify();
        }
    }

    /// Selects from where the range started to the row at `ix`, and only
    /// that.
    fn select_to(&mut self, ix: usize, cx: &mut Context<Self>) {
        let Some(path) = self.rows.get(ix).and_then(row_path).cloned() else {
            return;
        };
        let start = [&self.selection.anchor, &self.selection.lead]
            .into_iter()
            .flatten()
            .find_map(|path| Some((path.clone(), self.index_of(path)?)));
        let (anchor, from) = start.unwrap_or_else(|| (path.clone(), ix));
        self.selection = Selection {
            others: self.rows[from.min(ix)..=from.max(ix)]
                .iter()
                .filter_map(row_path)
                .filter(|other| **other != path)
                .cloned()
                .collect(),
            lead: Some(path),
            anchor: Some(anchor),
        };
        self.scroll.scroll_to_item(ix, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Moves to the next or previous row; with `extend` the selection
    /// stretches there instead.
    fn step(&mut self, forward: bool, extend: bool, cx: &mut Context<Self>) {
        self.sync_rows();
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
        if extend {
            self.select_to(next, cx);
        } else {
            self.select_index(next, cx);
        }
    }

    /// A press on `path`'s row selects it, so a menu acts on it at once.
    /// One on a row already selected keeps the selection, as it may be
    /// dragged from there, and so does one with Shift or Cmd: the click
    /// says what those do.
    fn press(&mut self, path: &Path, keep: bool, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus_handle, cx);
        self.select_when_shown.clear();
        let before = self.before_press.take();
        self.selection = match before {
            Some(before) if keep || before.contains(path) => before,
            _ => Selection::only(path.to_path_buf()),
        };
        cx.notify();
    }

    fn click(&mut self, path: &Path, event: &ClickEvent, cx: &mut Context<Self>) {
        let modifiers = event.modifiers();
        if modifiers.shift {
            self.sync_rows();
            if let Some(ix) = self.index_of(path) {
                self.select_to(ix, cx);
            }
        } else if modifiers.secondary(cx) {
            self.selection.toggle(path.to_path_buf());
            cx.notify();
        } else {
            self.activate(path, event.click_count() > 1, cx);
        }
    }

    /// A drag of `path`'s row starts: it takes everything selected if
    /// that's one of them. Gives what's drawn under the mouse, which names
    /// what goes, the folder rather than the row in it that was pressed.
    fn drag_started(&mut self, path: &Path, dragged: &DraggedFile) -> SharedString {
        let paths = if self.selection.contains(path) {
            self.selection.paths()
        } else {
            vec![path.to_path_buf()]
        };
        let label = match paths.as_slice() {
            [one] => one.file_name().unwrap_or_default().to_string_lossy().into(),
            several => format!("{} items", several.len()),
        };
        let paths = dragged.paths.get_or_init(|| paths.into());
        self.dragging = Some(paths.clone());
        self.drop_folder = None;
        label.into()
    }

    /// Whether the drag is meant, rather than a click that slipped. Until it
    /// is, nothing is tinted, opened or moved. It's the mouse that has to
    /// move, not rows scrolling under it.
    fn drag_meant(&mut self, window: &Window) -> bool {
        let mouse = window.mouse_position();
        if self
            .pressed_at
            .is_some_and(|at| (mouse - at).magnitude() >= DRAG_MEANT)
        {
            self.pressed_at = None;
        }
        self.pressed_at.is_none()
    }

    /// Whether `folder` can take `paths`: they aren't going into
    /// themselves, and aren't all there already.
    fn can_drop(paths: &[PathBuf], folder: &Path) -> bool {
        !paths.iter().any(|path| folder.starts_with(path))
            && !paths.iter().all(|path| path.parent() == Some(folder))
    }

    /// Finds the folder a drag is over, each time the tree is laid out, so
    /// the tint stays under the mouse when it's the rows that move: by
    /// scrolling, or as files come and go. The tree is laid out before its
    /// rows, which then say their folder; it's settled after the frame.
    fn aim(&mut self, bounds: Bounds<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let over = self.drag_meant(window) && bounds.contains(&window.mouse_position());
        self.drop_folder_next = over.then(PathBuf::new);
        let tree = cx.weak_entity();
        cx.defer(move |cx| {
            let _ = tree.update(cx, |this, cx| {
                let paths = this.dragging.as_deref().unwrap_or_default();
                let next = this
                    .drop_folder_next
                    .take()
                    .filter(|folder| Self::can_drop(paths, folder));
                if this.drop_folder == next {
                    return;
                }
                this.drop_folder = next;
                cx.notify();
                this.open_if_held(cx);
            });
        });
    }

    /// A closed folder that files are held over opens, to drop them
    /// further in.
    fn open_if_held(&mut self, cx: &mut Context<Self>) {
        self.opening = None;
        let Some(folder) = self.drop_folder.clone() else {
            return;
        };
        // A linked folder opens only when clicked.
        if self.expanded.contains(&folder)
            || !self.entry(&folder).is_some_and(|e| e.kind == Kind::Dir)
        {
            return;
        }
        self.opening = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(OPEN_WHEN_HELD).await;
            let _ = this.update(cx, |this, cx| {
                if cx.has_active_drag()
                    && this.drop_folder.as_ref() == Some(&folder)
                    && !this.expanded.contains(&folder)
                {
                    this.toggle(&folder, cx);
                }
            });
        }));
    }

    /// Files were let go over `folder`: the row that was under the mouse
    /// says so, whatever was tinted a frame before. Those from another
    /// worktree, whose tree was shown when the drag began, aren't taken.
    fn dropped(
        &mut self,
        dragged: &DraggedFile,
        folder: &Path,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        if dragged.root == self.root
            && self.drag_meant(window)
            && let Some(paths) = dragged.paths.get()
            && Self::can_drop(paths, folder)
        {
            cx.emit(TreeEvent::Move {
                paths: paths.to_vec(),
                folder: folder.to_path_buf(),
            });
        }
        cx.notify();
    }

    /// Left: close the selected folder, or else go to its parent.
    fn collapse(&mut self, cx: &mut Context<Self>) {
        self.sync_rows();
        let Some(selected) = self.selection.lead.clone() else {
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
        self.sync_rows();
        let Some(selected) = self.selection.lead.clone() else {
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

    /// A link to a folder is a file to Git, so it has a file's status.
    fn status_of(&self, entry: &Entry) -> Option<FileStatus> {
        if entry.kind == Kind::Dir {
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
        let focused = crate::focus::has_keyboard(&self.focus_handle, window);
        let renaming = self.edit.as_ref().and_then(|edit| match &edit.action {
            EditAction::Rename(path) => Some(path),
            EditAction::New(_) => None,
        });
        range
            .filter_map(|ix| self.rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| {
                let depth = row_depth(row);
                // A row is known by its path, so a press stays with its file
                // if rows come or go above it before the click or the drag.
                let id = match row_path(row) {
                    Some(path) => ElementId::Path(Arc::from(path.as_path())),
                    None => ("tree-row", ix).into(),
                };
                let base = tree_row(id, depth);
                match row {
                    Row::Error { message, .. } => base
                        .text_color(theme::red())
                        .text_xs()
                        .child(div().truncate().child(message.clone()))
                        .into_any_element(),
                    Row::Edit { .. } => self.render_edit(ix, depth, cx),
                    Row::Entry { entry, .. } if renaming == Some(&entry.path) => {
                        self.render_edit(ix, depth, cx)
                    }
                    // In line with the field's text: past the chevron and
                    // icon, and the field's own border and padding.
                    Row::EditError { message, .. } => base
                        .pl(px(10. + depth as f32 * 12. + 40.))
                        .text_color(theme::red())
                        .text_xs()
                        .child(div().truncate().child(message.clone()))
                        .into_any_element(),
                    Row::Entry {
                        entry, expanded, ..
                    } => {
                        let selected = self.selection.contains(&entry.path);
                        // For the top, the whole tree is tinted instead.
                        let dropping = self.drop_folder.as_ref().is_some_and(|folder| {
                            !folder.as_os_str().is_empty() && entry.path.starts_with(folder)
                        });
                        let status = self.status_of(entry);
                        let color = match status {
                            Some(status) => status_color(status),
                            None if entry.ignored => theme::faint(),
                            None => theme::text(),
                        };
                        let path = entry.path.clone();
                        let name: SharedString = entry.name.clone().into();
                        let dragged = DraggedFile {
                            root: self.root.clone(),
                            paths: OnceCell::new(),
                            escape: OnceCell::new(),
                        };
                        let tree = cx.entity().downgrade();
                        let into = if entry.kind.is_dir() {
                            entry.path.clone()
                        } else {
                            entry
                                .path
                                .parent()
                                .map(Path::to_path_buf)
                                .unwrap_or_default()
                        };
                        let selector = entry.path.clone();
                        base.debug_selector(move || {
                            format!("tree-row-{}", selector.to_string_lossy())
                        })
                        .cursor_pointer()
                        .when(selected, |el| {
                            el.bg(if focused {
                                theme::selected()
                            } else {
                                theme::hover()
                            })
                        })
                        .when(dropping, |el| el.bg(drop_tint()))
                        .when(!selected && !dropping, |el| {
                            el.hover(|s| s.bg(theme::hover()))
                        })
                        .child(tree_chevron(entry.kind.is_dir().then_some(*expanded)))
                        .child(
                            if entry.kind.is_dir() {
                                file_icons::folder_icon(&entry.path, *expanded)
                            } else {
                                file_icons::file_icon(&entry.path)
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
                        .when_some(status.filter(|_| entry.kind != Kind::Dir), |el, status| {
                            el.child(div().flex_1()).child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(status_color(status))
                                    .child(status.letter()),
                            )
                        })
                        .on_mouse_down(MouseButton::Left, {
                            let path = entry.path.clone();
                            cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                                let modifiers = event.modifiers;
                                let keep = modifiers.shift || modifiers.secondary(cx);
                                this.press(&path, keep, window, cx);
                            })
                        })
                        // A right click picks the row the menu acts on, or
                        // keeps all that's selected if it's one of them: New
                        // File and Paste then go by the row clicked.
                        .on_mouse_down(MouseButton::Right, {
                            let path = entry.path.clone();
                            cx.listener(move |this, _, window, cx| {
                                this.press(&path, false, window, cx);
                                this.selection.pick(&path);
                            })
                        })
                        .on_click(cx.listener({
                            let path = path.clone();
                            move |this, event: &ClickEvent, _, cx| this.click(&path, event, cx)
                        }))
                        .on_drag(dragged, {
                            let tree = tree.clone();
                            move |dragged, _, _, cx| {
                                // Before any key binding, wherever the keyboard is.
                                dragged.escape.get_or_init(|| {
                                    cx.intercept_keystrokes(|event, window, cx| {
                                        if event.keystroke.key == "escape" {
                                            cx.stop_active_drag(window);
                                            cx.stop_propagation();
                                        }
                                    })
                                });
                                let label = tree
                                    .update(cx, |tree, _| tree.drag_started(&path, dragged))
                                    .unwrap_or_default();
                                cx.new(|_| DragLabel(label))
                            }
                        })
                        .when(self.dragging.is_some(), |el| {
                            let into = into.clone();
                            el.on_prepaint(move |bounds, window, cx| {
                                let over = bounds.contains(&window.mouse_position());
                                let _ = tree.update(cx, |tree, _| {
                                    // Unset, the drag isn't meant yet, or the mouse
                                    // is outside the tree, over a part of the row
                                    // that's scrolled away.
                                    if over && tree.drop_folder_next.is_some() {
                                        tree.drop_folder_next = Some(into);
                                    }
                                });
                            })
                        })
                        .on_drop(cx.listener(move |this, dragged: &DraggedFile, window, cx| {
                            this.dropped(dragged, &into, window, cx)
                        }))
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
        flatten(&self.folders, &self.expanded)
            .iter()
            .map(|row| match row {
                Row::Entry { depth, entry, .. } => format!("{}{}", "  ".repeat(*depth), entry.name),
                Row::Error { depth, message } => format!("{}{message}", "  ".repeat(*depth)),
                Row::Edit { .. } | Row::EditError { .. } => unreachable!(),
            })
            .collect()
    }

    /// The name field, if one's open: its text, what's picked in it, and
    /// what's wrong with it.
    pub fn editing(&self, cx: &App) -> Option<(String, String, Option<String>)> {
        let edit = self.edit.as_ref()?;
        let input = edit.input.read(cx);
        Some((
            input.text().to_string(),
            input.selected_text().to_string(),
            edit.error.as_ref().map(|e| e.to_string()),
        ))
    }

    /// Types `text` into the name field, as if it were typed.
    pub fn type_in_field(&mut self, text: &str, cx: &mut Context<Self>) {
        if let Some(edit) = &self.edit {
            edit.input.update(cx, |input, cx| input.set_text(text, cx));
            self.check_edit(cx);
        }
    }

    pub fn cancel_field(&mut self, cx: &mut Context<Self>) {
        self.cancel_edit(cx);
    }

    /// The rows as drawn, name field and all, as `outline` gives them;
    /// the field shows as `[text]`.
    pub fn drawn(&mut self, cx: &App) -> Vec<String> {
        self.rows_stale = true;
        self.sync_rows();
        self.rows
            .iter()
            .map(|row| {
                let (depth, text) = match row {
                    Row::Entry { depth, entry, .. } => match &self.edit {
                        Some(Edit {
                            action: EditAction::Rename(path),
                            input,
                            ..
                        }) if *path == entry.path => {
                            (*depth, format!("[{}]", input.read(cx).text()))
                        }
                        _ => (*depth, entry.name.clone()),
                    },
                    Row::Error { depth, message } => (*depth, message.to_string()),
                    Row::Edit { depth } => (
                        *depth,
                        format!("[{}]", self.edit.as_ref().unwrap().input.read(cx).text()),
                    ),
                    Row::EditError { depth, message } => (*depth, format!("! {message}")),
                };
                format!("{}{text}", "  ".repeat(depth))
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
        self.selection.lead.as_deref()
    }

    /// Everything selected, by path.
    pub fn all_selected(&self) -> Vec<PathBuf> {
        let Selection { lead, others, .. } = &self.selection;
        let all: BTreeSet<&PathBuf> = others.iter().chain(lead).collect();
        all.into_iter().cloned().collect()
    }

    /// The folder a drag would drop into.
    pub fn drop_folder(&self) -> Option<&Path> {
        self.drop_folder.as_deref()
    }

    pub fn select(&mut self, path: Option<&str>) {
        self.selection = path
            .map(|path| Selection::only(path.into()))
            .unwrap_or_default();
    }
}

impl Render for FileTree {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_rows();
        if !cx.has_active_drag() {
            self.dragging = None;
            self.drop_folder = None;
            self.opening = None;
        }
        div()
            .id("file-tree")
            // While a name is typed, the tree's keys (arrows, F2, Delete)
            // are the field's, not the tree's.
            .key_context(if self.edit.is_some() {
                "FileTreeEditing"
            } else {
                "FileTree"
            })
            .track_focus(&self.focus_handle)
            .size_full()
            .on_action(cx.listener(|this, _: &SelectNext, _, cx| this.step(true, false, cx)))
            .on_action(cx.listener(|this, _: &SelectPrevious, _, cx| this.step(false, false, cx)))
            .on_action(cx.listener(|this, _: &ExtendNext, _, cx| this.step(true, true, cx)))
            .on_action(cx.listener(|this, _: &ExtendPrevious, _, cx| this.step(false, true, cx)))
            .on_action(cx.listener(|this, _: &Collapse, _, cx| this.collapse(cx)))
            .on_action(cx.listener(|this, _: &Expand, _, cx| this.expand(cx)))
            .on_action(cx.listener(|this, _: &Activate, _, cx| {
                if let Some(path) = this.selection.lead.clone() {
                    this.activate(&path, true, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Copy, _, cx| this.copy(cx)))
            .on_action(cx.listener(|this, _: &Paste, _, cx| this.paste(cx)))
            .on_action(cx.listener(|this, _: &NewFile, window, cx| {
                this.start_new(NewEntry::File, window, cx)
            }))
            .on_action(cx.listener(|this, _: &NewFolder, window, cx| {
                this.start_new(NewEntry::Folder, window, cx)
            }))
            .on_action(cx.listener(|this, _: &Rename, window, cx| this.start_rename(window, cx)))
            .on_action(cx.listener(|this, _: &Delete, _, cx| {
                let selected = this.selection.paths();
                if !selected.is_empty() {
                    cx.emit(TreeEvent::Delete(selected));
                }
            }))
            // Any press here selects nothing first; a row's own handler,
            // which runs after, selects it or puts back what was. So a press
            // on the empty space below the rows leaves nothing selected, and
            // New File goes at the top.
            // While a name is typed, a click away from it makes it, and
            // the selection is left for when that's done.
            .capture_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                // Any button, as GPUI drops what's dragged when any is let
                // go: a click on the way isn't meant to.
                this.pressed_at = Some(event.position);
                if this.edit.is_some() {
                    this.before_press = None;
                    return;
                }
                this.before_press = Some(std::mem::take(&mut this.selection));
                this.select_when_shown.clear();
                cx.notify();
            }))
            .when(self.dragging.is_some(), |el| {
                let tree = cx.weak_entity();
                el.relative().on_prepaint(move |bounds, window, cx| {
                    let _ = tree.update(cx, |tree, cx| tree.aim(bounds, window, cx));
                })
            })
            // The rows take what's let go on them; this is the space below.
            .on_drop(cx.listener(|this, dragged: &DraggedFile, window, cx| {
                this.dropped(dragged, Path::new(""), window, cx)
            }))
            .when(
                self.drop_folder
                    .as_ref()
                    .is_some_and(|folder| folder.as_os_str().is_empty()),
                |el| el.bg(drop_tint()),
            )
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
                    let (selected, one) = tree.upgrade().map_or((false, false), |tree| {
                        let selection = &tree.read(cx).selection;
                        let any = selection.lead.is_some();
                        (any, any && selection.others.is_empty())
                    });
                    let files = cx
                        .read_from_clipboard()
                        .is_some_and(|item| !clipboard_files(&item).is_empty());
                    menu.action_context(focus.clone())
                        .menu("New File", Box::new(NewFile))
                        .menu("New Folder", Box::new(NewFolder))
                        .separator()
                        .menu_with_enable("Copy", Box::new(Copy), selected)
                        .menu_with_enable("Paste", Box::new(Paste), files)
                        .separator()
                        .menu_with_enable("Rename", Box::new(Rename), one)
                        .menu_with_enable(
                            format!("Move to {}", crate::file_ops::TRASH),
                            Box::new(Delete),
                            selected,
                        )
                }
            })
    }
}

/// How far the mouse has to have been from where it was pressed for a drag
/// to be meant. GPUI starts one after 2px, which a click easily slips by. It's
/// under half a row, so from the middle of one the next can still be reached.
const DRAG_MEANT: f64 = 10.;

/// How long files are held over a closed folder before it opens.
const OPEN_WHEN_HELD: Duration = Duration::from_millis(600);

/// The folder that dragged files would go in, and what's in it.
fn drop_tint() -> gpui::Hsla {
    theme::accent().opacity(0.15)
}

/// What's drawn under the pointer while files are dragged.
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

/// How many folders one tree reads at once.
const READS_AT_ONCE: usize = 4;

pub fn status_color(status: FileStatus) -> gpui::Hsla {
    match status {
        FileStatus::Added | FileStatus::Untracked => theme::green(),
        FileStatus::Deleted => theme::red(),
        FileStatus::Modified | FileStatus::Staged | FileStatus::StagedRemoval => theme::yellow(),
        FileStatus::Renamed => theme::accent(),
    }
}

fn row_path(row: &Row) -> Option<&PathBuf> {
    match row {
        Row::Entry { entry, .. } => Some(&entry.path),
        Row::Error { .. } | Row::Edit { .. } | Row::EditError { .. } => None,
    }
}

fn row_depth(row: &Row) -> usize {
    match row {
        Row::Entry { depth, .. }
        | Row::Error { depth, .. }
        | Row::Edit { depth }
        | Row::EditError { depth, .. } => *depth,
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
        if crate::paths::reserved(&name) {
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
                        entry: Rc::clone(entry),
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

    fn loaded(entries: Vec<Entry>) -> Folder {
        Folder::Loaded(entries.into_iter().map(Rc::new).collect())
    }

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
                loaded(vec![
                    entry("src", Kind::Dir),
                    entry("docs", Kind::Dir),
                    entry("a.txt", Kind::File),
                ]),
            ),
            (
                PathBuf::from("src"),
                loaded(vec![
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
                loaded(vec![entry("docs/x.md", Kind::File)]),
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
                Row::Edit { .. } | Row::EditError { .. } => unreachable!(),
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

    #[gpui::test]
    async fn folders_are_read_when_shown_a_few_at_a_time(cx: &mut gpui::TestAppContext) {
        let (_dir, repo) = crate::git::tests::repo();
        fs::write(repo.join(".gitignore"), "build/\n").unwrap();
        fs::create_dir_all(repo.join("build/sub")).unwrap();
        fs::write(repo.join("build/sub/x.o"), "").unwrap();
        for ix in 0..8 {
            fs::create_dir_all(repo.join(format!("dir{ix}"))).unwrap();
        }
        let tree = cx.new(|cx| FileTree::new(repo.clone(), cx));
        // A change heard while the first read runs isn't lost.
        fs::write(repo.join("early.txt"), "").unwrap();
        tree.update(cx, |t, cx| t.files_changed(&["early.txt".into()], cx));
        assert!(tree.read_with(cx, |t, _| t.read_again.contains(Path::new(""))));
        cx.run_until_parked();
        assert!(tree.read_with(cx, |t, _| t.outline().contains(&"early.txt".into())));

        let open = |path: &str, cx: &mut gpui::TestAppContext| {
            tree.update(cx, |t, cx| t.toggle(Path::new(path), cx));
            cx.run_until_parked();
        };
        open("build", cx);
        open("build/sub", cx);
        assert!(tree.read_with(cx, |t, _| t.is_ignored("build/sub/x.o")));

        // Unignored: the folders below are read again with Git's new answer,
        // not the parent's old one.
        fs::write(repo.join(".gitignore"), "").unwrap();
        tree.update(cx, |t, cx| t.reload_all(cx));
        cx.run_until_parked();
        for path in ["build", "build/sub", "build/sub/x.o"] {
            assert!(!tree.read_with(cx, |t, _| t.is_ignored(path)), "{path}");
        }

        // A change in a closed folder is read when it's opened again.
        open("build", cx);
        fs::write(repo.join("build/sub/new.txt"), "").unwrap();
        tree.update(cx, |t, cx| {
            t.files_changed(&["build/sub/new.txt".into()], cx)
        });
        assert!(tree.read_with(cx, |t, _| t.reading.is_empty()));
        open("build", cx);
        assert!(
            tree.read_with(cx, |t, _| t.outline().contains(&"    new.txt".into())),
            "{:?}",
            tree.read_with(cx, |t, _| t.outline())
        );

        // Reloading many open folders reads only a few at once.
        for ix in 0..8 {
            open(&format!("dir{ix}"), cx);
        }
        tree.update(cx, |t, cx| t.reload_all(cx));
        tree.read_with(cx, |t, _| {
            assert_eq!(t.reading.len(), READS_AT_ONCE);
            assert!(!t.waiting.is_empty());
        });
        cx.run_until_parked();
        tree.read_with(cx, |t, _| {
            assert!(t.reading.is_empty() && t.waiting.is_empty())
        });

        // A link to a folder is a file to Git.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("build", repo.join("linked")).unwrap();
            tree.update(cx, |t, cx| t.files_changed(&["linked".into()], cx));
            let statuses = BTreeMap::from([(PathBuf::from("linked"), FileStatus::Untracked)]);
            tree.update(cx, |t, cx| t.set_statuses(Arc::new(statuses), cx));
            cx.run_until_parked();
            assert_eq!(
                tree.read_with(cx, |t, _| t.status("linked")),
                Some(FileStatus::Untracked)
            );
        }
    }

    #[test]
    fn rows_share_the_entries_they_show() {
        let folders = HashMap::from([(PathBuf::new(), loaded(vec![entry("a.txt", Kind::File)]))]);
        let rows = flatten(&folders, &BTreeSet::from([PathBuf::new()]));
        let (Some(Folder::Loaded(entries)), [Row::Entry { entry, .. }]) =
            (folders.get(Path::new("")), rows.as_slice())
        else {
            panic!("one row: {rows:?}");
        };
        assert!(Rc::ptr_eq(&entries[0], entry), "a row is a copy");
    }
}
