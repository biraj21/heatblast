//! Plain folders in the sidebar, such as the one several repositories are
//! cloned in: adding one along with its repositories, and its row. In the
//! list a folder is a `Project` with one worktree, itself, so terminals,
//! tabs, stars and what's restored work in it as in any other. It has no
//! branch, changes or history.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext as _, Context, Entity, FocusHandle, SharedString,
    UniformListScrollHandle, Window, div, prelude::*, px, uniform_list,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::menu::{ContextMenuExt as _, PopupMenu, PopupMenuItem};
use gpui_component::searchable_list::{SearchableListItem, SearchableVec};
use gpui_component::select::{Select, SelectState};
use gpui_component::{Disableable as _, Sizable as _};

use super::{
    Job, Modal, Notice, Project, ProjectKind, ProjectState, Workspace, Worktree, button,
    outlined_button, plural, row_details, scm_panel, scrolling, sticky, worktree_details,
};
use crate::config::FolderConfig;
use crate::git::{self, WorktreeEntry};
use crate::icons::Icon;
use crate::repo_scan::{self, Found};
use crate::{theme, truncated};

const ROW: f32 = 34.;

/// The dialog that adds a folder, or more of its repositories.
pub(super) struct AddFolder {
    pub(super) folder: PathBuf,
    /// Its repositories, or `None` while they're being looked for.
    pub(super) found: Option<Result<Vec<Found>, SharedString>>,
    /// Those unchecked: all are added unless they're picked out.
    pub(super) left_out: HashSet<PathBuf>,
    /// The owner to list the folder under.
    pub(super) owner: Entity<OwnerSelect>,
    /// The one most of its repositories belong to, which starts picked.
    detected: Option<String>,
    /// Folders picked along with this one, to ask about next.
    more: Vec<PathBuf>,
    /// Held while the dialog is open: the search stops without it.
    open: Arc<()>,
    scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

type OwnerSelect = SelectState<SearchableVec<OwnerChoice>>;

/// A GitHub owner to list a folder under, or none.
#[derive(Clone)]
pub(super) struct OwnerChoice(Option<String>);

impl SearchableListItem for OwnerChoice {
    type Value = Option<String>;

    fn title(&self) -> SharedString {
        self.0.clone().unwrap_or_else(|| "No org".into()).into()
    }

    fn value(&self) -> &Option<String> {
        &self.0
    }
}

/// `owners`, each once whatever its case, as first written.
fn each_once<'a>(owners: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut list: Vec<String> = Vec::new();
    for owner in owners {
        if !list.iter().any(|known| known.eq_ignore_ascii_case(owner)) {
            list.push(owner.to_string());
        }
    }
    list
}

/// Reads a folder, as `load_project` does a repository, without asking Git.
pub(super) fn load(folder: &Path) -> ProjectState {
    let gone = || anyhow::anyhow!("{} no longer exists", crate::paths::display(folder));
    ProjectState::Folder(folder.is_dir().then_some(()).ok_or_else(gone))
}

/// Whether two owners are one: GitHub ignores case.
fn same_owner(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (a, b) => a == b,
    }
}

/// A folder as the one worktree in its project.
pub(super) fn entry(folder: &Path) -> WorktreeEntry {
    WorktreeEntry {
        path: folder.to_path_buf(),
        branch: None,
        head: None,
        is_main: true,
        is_bare: false,
        locked: None,
        prunable: false,
    }
}

impl Project {
    pub(super) fn folder(config: &FolderConfig) -> Self {
        Self {
            kind: ProjectKind::Folder {
                owner: config.owner.clone(),
            },
            worktrees: vec![Worktree {
                entry: entry(&config.path),
                base: git::WorktreeBase::default(),
                files: None,
                gone: false,
            }],
            loaded: true,
            ..Self::new(config.path.clone(), true, None)
        }
    }
}

impl AddFolder {
    fn repos(&self) -> &[Found] {
        match &self.found {
            Some(Ok(found)) => found,
            _ => &[],
        }
    }
}

impl Workspace {
    pub(super) fn is_folder(&self, path: &Path) -> bool {
        self.project(path).is_some_and(Project::is_folder)
    }

    /// The folder selected, if it's one and not a worktree.
    pub(super) fn selected_folder(&self) -> Option<&Project> {
        let project = self.project(self.selected.as_deref()?)?;
        project.is_folder().then_some(project)
    }

    /// Whether a folder is selected, where there's no Git to do what was
    /// asked for. If so it says that, and what to do instead.
    pub(super) fn needs_repository(&mut self, to: &str, cx: &mut Context<Self>) -> bool {
        let Some(name) = self.selected_folder().map(|project| project.name.clone()) else {
            return false;
        };
        self.notice = Some(Notice {
            text: format!("{name} isn't a Git repository. Pick a worktree to {to}.").into(),
            is_error: false,
            command: None,
        });
        cx.notify();
        true
    }

    /// The file trees of folders show what's in the repositories in them
    /// too, whose own trees are all that hear of it otherwise.
    pub(super) fn files_changed_in_folders(
        &mut self,
        changed: &HashMap<PathBuf, Vec<PathBuf>>,
        cx: &mut Context<Self>,
    ) {
        for project in self.projects.iter().filter(|project| project.is_folder()) {
            let session = self.sessions.get(&project.root);
            let Some((tree, _)) = session.and_then(|session| session.tree.as_ref()) else {
                continue;
            };
            let mut inside: Vec<PathBuf> = Vec::new();
            for (worktree, paths) in changed {
                let Ok(within) = worktree.strip_prefix(&project.root) else {
                    continue;
                };
                if within.as_os_str().is_empty() {
                    continue;
                }
                inside.extend(paths.iter().map(|path| within.join(path)));
                // Deleted whole, it goes from the folder it was in.
                if !worktree.exists() {
                    inside.push(within.to_path_buf());
                }
            }
            if !inside.is_empty() {
                tree.update(cx, |tree, cx| tree.files_changed(&inside, cx));
            }
        }
    }

    // ---------- One row for each path ----------

    /// Leaves one row for each path, as all at the same one have the same
    /// tabs. `root`'s worktrees have just been read: one that's there takes
    /// the place of a folder, and its star, or of what another repository
    /// had there before. One that Git only remembers, its files gone, gives
    /// way instead. Git doesn't say that of a locked one, so its `.git` is
    /// looked for too.
    pub(super) fn settle_rows(&mut self, root: &Path, cx: &mut Context<Self>) {
        let others = self.projects.iter().filter(|p| p.root != root);
        let others = others.flat_map(|p| &p.worktrees).map(|w| &w.entry.path);
        let folders = self.config.folders.iter().map(|f| &f.path);
        let others: HashSet<PathBuf> = others.chain(folders).cloned().collect();
        let mut projects = self.projects.iter_mut();
        let Some(project) = projects.find(|p| p.root == root && !p.is_folder()) else {
            return;
        };
        let is_there = |w: &Worktree| w.is_live() && w.entry.path.join(".git").exists();
        project
            .worktrees
            .retain(|w| !others.contains(&w.entry.path) || is_there(w));
        let mut taken: Vec<PathBuf> = project
            .worktrees
            .iter()
            .map(|w| w.entry.path.clone())
            .filter(|path| others.contains(path))
            .collect();
        for project in &mut self.projects {
            if project.root != root && !project.is_folder() {
                let is_taken = |w: &Worktree| taken.contains(&w.entry.path);
                project.worktrees.retain(|w| !is_taken(w));
            }
        }
        taken.retain(|path| self.config.folder(path).is_some());
        if taken.is_empty() {
            return;
        }
        for path in taken {
            let starred = self.config.folder(&path).is_some_and(|f| f.starred);
            if starred && let Some(project) = self.config.project_mut(root) {
                project.starred.insert(path.clone());
            }
            self.config.folders.retain(|f| f.path != path);
            self.projects.retain(|p| !p.is_folder() || p.root != path);
            self.queue.cancel(&Job::Project(path));
        }
        // The folder was in sight, so what it is now should be.
        self.set_expanded(root, true, cx);
        self.save_config(cx);
    }

    /// Takes a worktree at `folder` off its repository's list. Folders are
    /// only added where Git finds no repository, so it's gone, and reading
    /// the worktrees again puts it back if not.
    pub(super) fn make_way_for_folder(&mut self, folder: &Path, cx: &mut Context<Self>) {
        let mut changed = Vec::new();
        for project in self.projects.iter_mut().filter(|p| !p.is_folder()) {
            let before = project.worktrees.len();
            project.worktrees.retain(|w| w.entry.path != folder);
            if project.worktrees.len() != before {
                changed.push(project.root.clone());
            }
        }
        for root in changed {
            self.refresh_project(&root, cx);
        }
    }

    // ---------- Adding ----------

    /// Opens the dialog for the first of `folders`, which aren't in a
    /// repository, and then for each of the others.
    pub(super) fn ask_about_folders(
        &mut self,
        mut folders: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let folder = loop {
            if folders.is_empty() {
                return;
            }
            let picked = folders.remove(0);
            // As Git spells the repositories in it.
            let folder = picked.canonicalize().unwrap_or(picked);
            if !self.can_be_saved(&folder, cx) {
                continue;
            }
            if self.project(&folder).is_none_or(Project::is_folder) {
                break folder;
            }
            self.show_error(format!(
                "{} is in the list as a repository, but isn't one now. Remove it there to add \
                 it as a folder.",
                crate::paths::display(&folder)
            ));
            cx.notify();
        };
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let owner = cx.new(|cx| SelectState::new(SearchableVec::new(Vec::new()), None, window, cx));
        // What's said of the pick changes with it.
        cx.observe(&owner, |_, _, cx| cx.notify()).detach();
        let adding = AddFolder {
            folder: folder.clone(),
            found: None,
            left_out: HashSet::new(),
            owner,
            detected: None,
            more: folders,
            open: Arc::new(()),
            scroll: UniformListScrollHandle::new(),
            focus,
        };
        let wanted = Arc::downgrade(&adding.open);
        let id = self.open_modal(Modal::AddFolder(adding));
        cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(
                    async move { repo_scan::scan(&folder, || wanted.strong_count() > 0) },
                )
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                let known = this.owners();
                let Some(Modal::AddFolder(adding)) = this.modal_for(id) else {
                    return;
                };
                adding.found = Some(found.map_err(|error| format!("{error:#}").into()));
                let theirs = adding.repos().iter().filter_map(|r| r.owner.as_deref());
                let owners = each_once(known.iter().map(String::as_str).chain(theirs));
                // Spelled as it is in the list, to be the one picked there.
                let most = repo_scan::main_owner(adding.repos()).and_then(|most| {
                    let same = |owner: &&String| owner.eq_ignore_ascii_case(&most);
                    owners.iter().find(same).cloned()
                });
                adding.detected.clone_from(&most);
                let choices = owners.into_iter().map(Some).chain([None]);
                let choices = SearchableVec::new(choices.map(OwnerChoice).collect::<Vec<_>>());
                adding.owner.clone().update(cx, |owner, cx| {
                    owner.set_items(choices, window, cx);
                    owner.set_selected_value(&most, window, cx);
                });
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// The GitHub owners in the sidebar, in its order.
    fn owners(&self) -> Vec<String> {
        let groups = self.projects_by_owner();
        each_once(groups.iter().filter_map(|group| group.owner))
    }

    /// Whether a repository found can be added: it isn't in the list yet,
    /// and the config can hold its path.
    fn can_add_repo(&self, root: &Path) -> bool {
        self.project(root).is_none() && root.to_str().is_some()
    }

    /// The repositories the dialog would add: those checked that can be.
    pub(super) fn repos_to_add(&self, adding: &AddFolder) -> Vec<PathBuf> {
        adding
            .repos()
            .iter()
            .map(|repo| &repo.root)
            .filter(|root| !adding.left_out.contains(*root) && self.can_add_repo(root))
            .cloned()
            .collect()
    }

    /// Closes the dialog. If it had nothing to add, that's all there was to
    /// do in it, so the next folder picked comes up. Cancelling one that has
    /// something stops there.
    pub(super) fn close_add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::AddFolder(adding)) = &self.modal else {
            return;
        };
        let more = if adding.found.is_some() && !self.has_something_to_add(adding) {
            adding.more.clone()
        } else {
            Vec::new()
        };
        self.close_modal(window, cx);
        self.ask_about_folders(more, window, cx);
    }

    fn has_something_to_add(&self, adding: &AddFolder) -> bool {
        matches!(adding.found, Some(Ok(_)))
            && (!self.is_folder(&adding.folder) || !self.repos_to_add(adding).is_empty())
    }

    /// Adds what the dialog says, then shows the folder with a terminal in
    /// it, as for a new worktree, or asks about the next one.
    pub(super) fn add_folder(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::AddFolder(adding)) = &self.modal else {
            return;
        };
        if adding.found.is_none() {
            return;
        }
        if !self.has_something_to_add(adding) {
            return self.close_add_folder(window, cx);
        }
        let repos = self.repos_to_add(adding);
        let listed = self.is_folder(&adding.folder);
        let owner = adding.owner.read(cx).selected_value().cloned().flatten();
        let (folder, more) = (adding.folder.clone(), adding.more.clone());
        self.close_modal(window, cx);
        if !listed {
            self.insert_folder(folder.clone(), owner, cx);
        }
        for root in repos {
            self.insert_project(root, cx);
        }
        if !more.is_empty() {
            self.ask_about_folders(more, window, cx);
        } else if !listed {
            self.select(folder.clone(), window, cx);
            self.open_terminal(&folder, window, cx);
        }
    }

    pub(super) fn insert_folder(
        &mut self,
        folder: PathBuf,
        owner: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.show_starred(false, cx);
        // Another copy of Heatblast may have added it already.
        if self.config.folder(&folder).is_none() {
            self.make_way_for_folder(&folder, cx);
            let config = FolderConfig::new(folder.clone(), owner);
            self.projects.push(Project::folder(&config));
            self.config.folders.push(config);
            self.save_config(cx);
        }
        self.refresh_project(&folder, cx);
        cx.notify();
    }

    /// Lists a folder under another owner, or under none.
    pub(super) fn set_folder_owner(
        &mut self,
        folder: &Path,
        owner: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let Some(config) = self.config.folder_mut(folder) else {
            return;
        };
        config.owner.clone_from(&owner);
        let listed = self.projects.iter_mut().find(|p| p.root == folder);
        if let Some(ProjectKind::Folder { owner: listed }) = listed.map(|p| &mut p.kind) {
            *listed = owner;
        }
        self.save_config(cx);
        cx.notify();
    }

    fn check_repo(&mut self, root: &Path, cx: &mut Context<Self>) {
        if let Some(Modal::AddFolder(adding)) = &mut self.modal {
            if !adding.left_out.remove(root) {
                adding.left_out.insert(root.to_path_buf());
            }
            cx.notify();
        }
    }

    /// Checks every repository, or with all of them checked, none.
    fn check_all_repos(&mut self, cx: &mut Context<Self>) {
        if let Some(Modal::AddFolder(adding)) = &mut self.modal {
            let none = adding.left_out.is_empty();
            let all = adding.repos().iter().map(|repo| repo.root.clone());
            adding.left_out = all.filter(|_| none).collect();
            cx.notify();
        }
    }

    // ---------- Drawing ----------

    /// A folder's row: one line lighter than a project's name, with a folder
    /// where that has its arrow, and what's open in it below.
    pub(super) fn render_folder(
        &self,
        ix: usize,
        project: &Project,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let path = project.root.clone();
        let is_selected = self.selected.as_ref() == Some(&path);
        let menu_open = self.worktree_menu.as_ref() == Some(&path);
        let starred = self.is_starred(project, &path);
        let session = self.sessions.get(&path);
        let terminals = session.map_or(0, |s| s.terminals().count());
        let dot = self.dot(&path, cx);
        let menu = self.folder_menu(project, cx);
        let options = self.row_options(("folder-options", ix), &path, menu.clone(), cx);
        let name = project.name.clone();
        // Under the name, not the icon.
        let under = || div().pl(px(22.));
        div().pt(sticky::PROJECT_GAP).child(
            div()
                .id(("folder", ix))
                .debug_selector(move || format!("folder-{name}"))
                .group("worktree-row")
                .relative()
                .flex()
                .flex_col()
                .px_2()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .when(is_selected, |el| el.bg(theme::selected()))
                .when(!is_selected && !menu_open, |el| {
                    el.hover(|s| s.bg(theme::hover()))
                })
                .when(!is_selected && menu_open, |el| el.bg(theme::hover()))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(Icon::Folder.view(theme::muted()))
                        .child(
                            truncated::label(
                                ("folder-name", ix),
                                crate::paths::display(&path).into(),
                                project.name.clone(),
                                starred.then(|| {
                                    let star = Icon::Star.sized(px(13.), theme::yellow());
                                    (star.ml(px(6.)).into_any_element(), px(19.))
                                }),
                                &self.cut_labels,
                            )
                            .when(!is_selected, |el| {
                                el.text_color(theme::text().opacity(0.75))
                            }),
                        ),
                )
                .when_some(worktree_details(terminals, None), |el, details| {
                    el.child(under().child(row_details(("folder-status", ix), dot, details)))
                })
                .when_some(project.error.clone(), |el, error| {
                    el.child(under().text_xs().text_color(theme::red()).child(error))
                })
                .child(options)
                .on_click(
                    cx.listener(move |this, _, window, cx| this.select(path.clone(), window, cx)),
                )
                .context_menu(menu),
        )
    }

    fn folder_menu(
        &self,
        project: &Project,
        cx: &mut Context<Self>,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + Clone + 'static + use<>
    {
        type Do = fn(&mut Workspace, PathBuf, &mut Window, &mut Context<Workspace>);
        let workspace = cx.entity().downgrade();
        let path = project.root.clone();
        let owner = project.owner().map(str::to_string);
        let owners = self.owners();
        let star = if self.is_starred(project, &path) {
            "Unstar Folder"
        } else {
            "Star Folder"
        };
        move |menu, window, cx| {
            let item = |label: &'static str, icon: Icon, act: Do| {
                let (workspace, path) = (workspace.clone(), path.clone());
                PopupMenuItem::new(label)
                    .icon(gpui_component::Icon::empty().path(icon.path()))
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |w, cx| act(w, path.clone(), window, cx));
                    })
            };
            menu.item(item(star, Icon::Star, |w, path, _, cx| {
                w.toggle_star(&path, cx)
            }))
            .item(item("Copy Folder Path", Icon::Copy, |_, path, _, cx| {
                let path = path.to_string_lossy().into_owned();
                cx.write_to_clipboard(gpui::ClipboardItem::new_string(path));
            }))
            .separator()
            // With no owner in the list there's nothing to pick from.
            .when(!owners.is_empty(), |menu| {
                let (workspace, path) = (workspace.clone(), path.clone());
                let (owners, owner) = (owners.clone(), owner.clone());
                menu.submenu("Show Under", window, cx, move |menu, _, _| {
                    let choices = owners.iter().cloned().map(Some).chain([None]);
                    choices.fold(menu, |menu, choice| {
                        let (workspace, path) = (workspace.clone(), path.clone());
                        menu.item(
                            PopupMenuItem::new(OwnerChoice(choice.clone()).title())
                                .checked(same_owner(choice.as_deref(), owner.as_deref()))
                                .on_click(move |_, _, cx| {
                                    let _ = workspace.update(cx, |w, cx| {
                                        w.set_folder_owner(&path, choice.clone(), cx)
                                    });
                                }),
                        )
                    })
                })
            })
            .item(item(
                "Add Repositories…",
                Icon::Plus,
                |w, path, window, cx| w.ask_about_folders(vec![path], window, cx),
            ))
            .separator()
            .item(
                item(
                    "Remove from Heatblast…",
                    Icon::X,
                    |w, path, window, cx| w.remove_project(&path, window, cx),
                )
                .danger(),
            )
        }
    }

    pub(super) fn render_add_folder(
        &self,
        adding: &AddFolder,
        viewport_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = Path::new(&adding.folder).file_name().map_or_else(
            || crate::paths::display(&adding.folder),
            |name| name.to_string_lossy().into_owned(),
        );
        let listed = self.is_folder(&adding.folder);
        let count = adding.repos().len();
        let to_add = self.repos_to_add(adding).len();
        let is_new = |repo: &&Found| self.can_add_repo(&repo.root);
        let new = adding.repos().iter().filter(is_new).count();
        let repositories = match count {
            1 => "1 Git repository".to_string(),
            n => format!("{n} Git repositories"),
        };
        let have = |repo: &Found| self.project(&repo.root).is_some();
        let none_new = if adding.repos().iter().all(have) {
            "already in your projects"
        } else {
            "with nothing left to add"
        };
        let (about, color) = match &adding.found {
            None => ("Looking for Git repositories…".into(), theme::muted()),
            Some(Err(error)) => (error.clone(), theme::red()),
            Some(Ok(_)) => {
                let text = match (listed, count, new) {
                    (false, 0, _) => "There are no Git repositories in this folder. You can still \
                                      open terminals in it."
                        .to_string(),
                    (true, 0, _) => "There are no Git repositories in this folder.".to_string(),
                    (false, _, 0) => format!(
                        "You can open terminals in this folder. It has {repositories}, {none_new}."
                    ),
                    (true, _, 0) => {
                        format!("This folder has {repositories}, {none_new}.")
                    }
                    (false, ..) => format!(
                        "You can open terminals in this folder. It has {repositories}: the \
                         checked ones are added as projects too."
                    ),
                    (true, ..) => format!(
                        "This folder has {repositories}. The checked ones are added as projects."
                    ),
                };
                (text.into(), theme::muted())
            }
        };
        let action = match (&adding.found, listed, to_add) {
            (Some(Ok(_)), false, 0) => Some("Add Folder".to_string()),
            (Some(Ok(_)), false, n) => Some(format!("Add Folder and {}", plural(n, "Repo"))),
            (Some(Ok(_)), true, n) if n > 0 => Some(format!("Add {}", plural(n, "Repo"))),
            _ => None,
        };
        // Only worth asking with an owner to pick, and once the search has
        // said which they are.
        let choose = !listed
            && matches!(adding.found, Some(Ok(_)))
            && !(self.owners().is_empty() && adding.repos().iter().all(|r| r.owner.is_none()));
        let owner = adding.owner.read(cx).selected_value().cloned().flatten();
        let why = match &owner {
            None => "Listed at the end, with projects not on GitHub.",
            Some(_) if owner == adding.detected => {
                "Detected: most of these repositories are in it."
            }
            Some(_) => "You can change this later in its menu.",
        };
        // With nothing to add there's nothing to cancel.
        let close = if action.is_none() && adding.found.is_some() {
            "Close"
        } else {
            "Cancel"
        };
        // As in Clean Up: as tall as its rows, up to what the window leaves,
        // and a half row says there are more.
        let room = (viewport_height - px(330.)).clamp(px(ROW * 2.5), px(ROW * 11.5));
        div()
            .track_focus(&adding.focus)
            .debug_selector(|| "add-folder".into())
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.modifiers.modified() {
                    return;
                }
                // Return in the dropdown is its own.
                let own_focus = matches!(
                    &this.modal,
                    Some(Modal::AddFolder(adding)) if adding.focus.is_focused(window)
                );
                match event.keystroke.key.as_str() {
                    "enter" if own_focus && !event.is_held => this.add_folder(window, cx),
                    "escape" => this.close_add_folder(window, cx),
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
                    .flex_none()
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(if listed {
                                format!("Add repositories from {name}")
                            } else {
                                format!("Add {name}")
                            }),
                    )
                    .child(div().text_color(color).child(about)),
            )
            .when(count > 0, |el| {
                let list = uniform_list(
                    "add-folder-repos",
                    count,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        this.render_found_repos(range, cx)
                    }),
                )
                .track_scroll(&adding.scroll)
                .h(px(ROW * count as f32).min(room));
                el.child(
                    div()
                        .flex()
                        .flex_none()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child("Repositories"),
                        )
                        .when(new > 0, |el| {
                            let label = if adding.left_out.is_empty() {
                                "Select None"
                            } else {
                                "Select All"
                            };
                            el.child(
                                outlined_button("check-repos", label)
                                    .debug_selector(|| "check-repos".into())
                                    .on_click(
                                        cx.listener(|this, _, _, cx| this.check_all_repos(cx)),
                                    ),
                            )
                        }),
                )
                .child(scrolling(&adding.scroll, list).flex_none())
            })
            .when(choose, |el| {
                el.child(
                    div()
                        .debug_selector(|| "folder-owner".into())
                        .flex()
                        .flex_none()
                        .items_center()
                        .gap_4()
                        .pt_3()
                        .border_t_1()
                        .border_color(theme::border())
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(
                                    div()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .child("Show under"),
                                )
                                .child(div().text_xs().text_color(theme::muted()).child(why)),
                        )
                        .child(
                            div()
                                .flex_none()
                                .w(px(230.))
                                .child(Select::new(&adding.owner).menu_max_h(px(260.))),
                        ),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("cancel", close)
                            .debug_selector(|| "add-folder-cancel".into())
                            .on_click(
                                cx.listener(|this, _, window, cx| {
                                    this.close_add_folder(window, cx)
                                }),
                            ),
                    )
                    .when_some(action, |el, action| {
                        el.child(
                            button("add-folder", action)
                                .debug_selector(|| "add-folder-confirm".into())
                                .bg(theme::selected())
                                .text_color(theme::text())
                                .on_click(
                                    cx.listener(|this, _, window, cx| this.add_folder(window, cx)),
                                ),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_found_repos(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Modal::AddFolder(adding)) = &self.modal else {
            return Vec::new();
        };
        let repos = range.filter_map(|ix| adding.repos().get(ix));
        repos
            .map(|repo| {
                let have = self.project(&repo.root).is_some();
                let can_add = self.can_add_repo(&repo.root);
                let root = repo.root.clone();
                let selector = repo.name.clone();
                // The folder it's in is fainter, so the names stand out.
                let split = repo
                    .name
                    .rfind(std::path::MAIN_SEPARATOR)
                    .map_or(0, |at| at + 1);
                let (within, name) = repo.name.split_at(split);
                let note: SharedString = match (have, &repo.owner) {
                    (true, _) => "Already added".into(),
                    _ if !can_add => "Can't be added: its path isn't valid UTF-8".into(),
                    (false, Some(owner)) => owner.clone().into(),
                    (false, None) => "Not on GitHub".into(),
                };
                div()
                    .id(scm_panel::identity_id("found-repo", &repo.root))
                    .debug_selector(move || format!("found-{selector}"))
                    .h(px(ROW))
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_2()
                    .rounded_md()
                    // The whole row is the button, as in Clean Up.
                    .child(
                        Checkbox::new(scm_panel::identity_id("found-repo-box", &repo.root))
                            .checked(have || can_add && !adding.left_out.contains(&repo.root))
                            .disabled(!can_add)
                            .small()
                            .tab_stop(false),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .when(!can_add, |el| el.text_color(theme::muted()))
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(theme::muted())
                                    .child(within.to_string()),
                            )
                            .child(div().min_w_0().truncate().child(name.to_string())),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(theme::muted())
                            .child(note),
                    )
                    .when(can_add, |el| {
                        el.cursor_pointer()
                            .hover(|s| s.bg(theme::hover()))
                            .on_click(cx.listener(move |this, _, _, cx| this.check_repo(&root, cx)))
                    })
                    .into_any_element()
            })
            .collect()
    }
}
