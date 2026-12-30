//! The Clean Up dialog: a project's worktrees and branches in one list,
//! grouped by whether deleting them loses anything, with boxes to pick them.
//!
//! It never forces Git. A worktree with uncommitted changes, or something
//! running in it, is listed with the reason but can't be picked: Delete
//! Worktree, in its own menu, asks about each thing it would lose.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{
    AnyElement, AppContext as _, AsyncWindowContext, Context, FocusHandle, SharedString,
    UniformListScrollHandle, WeakEntity, Window, div, prelude::*, px, uniform_list,
};
use gpui_component::checkbox::Checkbox;
use gpui_component::{Disableable as _, Sizable as _};

use super::{
    Modal, Notice, RemovalCheck, Workspace, button, danger_button, file_size, outlined_button,
    plural, scm_panel, scrolling,
};
use crate::cleanup::{self, Group, Item, Key, Staying};
use crate::{git, theme};

const ROW: f32 = 46.;

pub(super) struct CleanUp {
    pub(super) project: PathBuf,
    /// What was found, or `None` while it's being looked for.
    pub(super) found: Option<Result<Vec<Item>, SharedString>>,
    /// Those to delete: none until picked.
    pub(super) picked: HashSet<Key>,
    /// Whether picked worktrees' branches go too. Off unless checked.
    pub(super) with_branches: bool,
    /// The room each worktree takes, filled in one by one.
    sizes: HashMap<PathBuf, u64>,
    /// How the last delete went, and whether that's a problem.
    pub(super) note: Option<(SharedString, bool)>,
    pub(super) deleting: bool,
    /// Held while the dialog is open: adding up sizes stops without it.
    open: Arc<()>,
    pub(super) scroll: UniformListScrollHandle,
    focus: FocusHandle,
}

/// A line of the list.
enum Row<'a> {
    Heading(Group, usize),
    Item(&'a Item),
}

impl CleanUp {
    pub(super) fn items(&self) -> &[Item] {
        match &self.found {
            Some(Ok(found)) => found,
            _ => &[],
        }
    }

    pub(super) fn picked(&self) -> impl Iterator<Item = &Item> {
        self.items()
            .iter()
            .filter(|item| self.picked.contains(&item.key()))
    }

    fn rows(&self) -> Vec<Row<'_>> {
        let mut rows = Vec::new();
        for group in [Group::Safe, Group::Check, Group::InUse] {
            let items: Vec<&Item> = self
                .items()
                .iter()
                .filter(|item| item.group() == group)
                .collect();
            if !items.is_empty() {
                rows.push(Row::Heading(group, items.len()));
                rows.extend(items.into_iter().map(Row::Item));
            }
        }
        rows
    }

    /// How many worktrees and branches would be deleted, and how many
    /// branches would go only if the box is checked.
    fn counts(&self) -> (usize, usize, usize) {
        let (mut worktrees, mut branches, mut theirs) = (0, 0, 0);
        for item in self.picked() {
            match (&item.folder, &item.branch) {
                (Some(_), branch) => {
                    worktrees += 1;
                    theirs += usize::from(branch.is_some());
                }
                (None, _) => branches += 1,
            }
        }
        if self.with_branches {
            branches += theirs;
        }
        (worktrees, branches, theirs)
    }

    /// What deleting the picked ones may lose, or `None` when that's
    /// nothing.
    fn loss(&self) -> Option<String> {
        let losing: Vec<&Item> = self
            .picked()
            .filter(|item| item.loses(self.with_branches))
            .collect();
        match losing.as_slice() {
            [] => None,
            [one] => Some(format!(
                "{} has work that isn't merged or pushed, and may be lost.",
                one.name
            )),
            many => Some(format!(
                "{} of these have work that isn't merged or pushed, and may be lost.",
                many.len()
            )),
        }
    }
}

fn plural_branches(n: usize) -> String {
    match n {
        1 => "1 branch".into(),
        n => format!("{n} branches"),
    }
}

/// "3 worktrees and 1 branch", or just one of them.
fn both(worktrees: usize, branches: usize) -> String {
    match (worktrees, branches) {
        (worktrees, 0) => plural(worktrees, "worktree"),
        (0, branches) => plural_branches(branches),
        _ => format!(
            "{} and {}",
            plural(worktrees, "worktree"),
            plural_branches(branches)
        ),
    }
}

/// Why a worktree isn't to be deleted from here, from what Git says.
pub(super) fn in_use(check: &RemovalCheck) -> Option<String> {
    let mut reasons = Vec::new();
    if check.locked.is_some() {
        reasons.push("locked");
    }
    if check.uncommitted {
        reasons.push("uncommitted changes");
    }
    if check.submodules {
        reasons.push("has submodules");
    }
    // Not knowing what's only there isn't knowing there's nothing.
    if check.unknown.is_some() || check.ignored_unknown {
        reasons.push("couldn't be checked");
    }
    (!reasons.is_empty()).then(|| reasons.join(", "))
}

/// The ignored files only a worktree has, but for what builds and installs
/// make again: with those, no worktree that was built would be safe to
/// delete.
fn only_here(check: RemovalCheck) -> Vec<String> {
    let mut files = check.ignored;
    files.retain(|name| !git::made_again(name));
    files
}

/// Whether Git is partway through something in `worktree`, such as a
/// rebase, which leaves its files clean and its HEAD detached.
fn midway(worktree: &Path) -> bool {
    git::linked_git_dir(worktree).is_some_and(|dir| {
        [
            "rebase-merge",
            "rebase-apply",
            "MERGE_HEAD",
            "CHERRY_PICK_HEAD",
            "REVERT_HEAD",
            "BISECT_LOG",
        ]
        .iter()
        .any(|name| dir.join(name).exists())
    })
}

/// Everything there is to clean up, with what holds each worktree. `busy`
/// is what Heatblast knows is going on in them.
fn read(
    root: &Path,
    staying: &Staying,
    busy: &HashMap<PathBuf, String>,
) -> anyhow::Result<Vec<Item>> {
    let mut found = cleanup::read(root, staying)?;
    for folder in found.iter_mut().filter_map(|item| item.folder.as_mut()) {
        folder.in_use = busy.get(&folder.path).cloned();
        if folder.in_use.is_none() {
            let check = RemovalCheck::read(root, &folder.path);
            folder.in_use = if midway(&folder.path) {
                Some("a rebase or merge under way".into())
            } else {
                in_use(&check)
            };
            folder.only_here = only_here(check);
        }
    }
    Ok(found)
}

impl Workspace {
    pub(super) fn open_clean_up(
        &mut self,
        project: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        self.open_modal(Modal::CleanUp(CleanUp {
            project,
            found: None,
            picked: HashSet::new(),
            with_branches: false,
            sizes: HashMap::new(),
            note: None,
            deleting: false,
            open: Arc::new(()),
            scroll: UniformListScrollHandle::new(),
            focus,
        }));
        self.read_clean_up(cx);
        cx.notify();
    }

    fn clean_up(&mut self, id: u64) -> Option<&mut CleanUp> {
        match self.modal_for(id) {
            Some(Modal::CleanUp(clean_up)) => Some(clean_up),
            _ => None,
        }
    }

    /// What's going on in a worktree that deleting it would stop.
    fn busy_in(&self, path: &Path, cx: &gpui::App) -> Option<String> {
        if self.removing.contains(path) || self.deleting.contains(path) {
            return Some("being deleted".into());
        }
        if self.pushing.contains(path) {
            return Some("being pushed".into());
        }
        self.stops_in(path, cx)
    }

    /// The part of [`Self::busy_in`] that's lost if it's deleted anyway:
    /// what's running, or not saved.
    fn stops_in(&self, path: &Path, cx: &gpui::App) -> Option<String> {
        match self.stop_counts(|p| p == path, cx) {
            (0, 0) => None,
            (0, unsaved) => Some(plural(unsaved, "unsaved file")),
            (running, _) => Some(format!("{} running", plural(running, "terminal"))),
        }
    }

    /// The project's branches that aren't leftovers.
    fn staying(&self, root: &Path) -> Staying {
        let Some(project) = self.project(root) else {
            return Staying::default();
        };
        let compared = project.worktrees.iter().map(|w| w.base.base.clone());
        Staying {
            bases: project.base().cloned().into_iter().collect(),
            compared: compared.flatten().collect(),
        }
    }

    /// Looks at the project's worktrees and branches, for the open dialog.
    fn read_clean_up(&mut self, cx: &mut Context<Self>) {
        let id = self.modal_id;
        let Some(root) = self.clean_up(id).map(|c| c.project.clone()) else {
            return;
        };
        let staying = self.staying(&root);
        let worktrees = self.project(&root).into_iter().flat_map(|p| &p.worktrees);
        let busy: HashMap<PathBuf, String> = worktrees
            .filter_map(|w| {
                let path = w.entry.path.clone();
                let busy = self.busy_in(&path, cx)?;
                Some((path, busy))
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let found = cx
                .background_spawn(async move { read(&root, &staying, &busy) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(clean_up) = this.clean_up(id) {
                    clean_up.found = Some(found.map_err(|error| format!("{error:#}").into()));
                    this.measure_clean_up(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Adds up the worktrees' sizes, one at a time: a big one takes seconds.
    fn measure_clean_up(&mut self, cx: &mut Context<Self>) {
        let id = self.modal_id;
        let Some(clean_up) = self.clean_up(id) else {
            return;
        };
        let open = Arc::downgrade(&clean_up.open);
        let folders: Vec<PathBuf> = clean_up
            .items()
            .iter()
            .filter_map(|item| Some(item.folder.as_ref()?.path.clone()))
            .filter(|path| !clean_up.sizes.contains_key(path))
            .collect();
        cx.spawn(async move |this, cx| {
            for folder in folders {
                let (task_folder, open) = (folder.clone(), open.clone());
                let size = cx
                    .background_spawn(async move {
                        cleanup::disk_size(&task_folder, || open.strong_count() > 0)
                    })
                    .await;
                let shown = this.update(cx, |this, cx| {
                    let (Some(clean_up), Some(size)) = (this.clean_up(id), size) else {
                        return false;
                    };
                    clean_up.sizes.insert(folder, size);
                    cx.notify();
                    true
                });
                if !shown.unwrap_or(false) {
                    return;
                }
            }
        })
        .detach();
    }

    fn change_clean_up(&mut self, change: impl FnOnce(&mut CleanUp), cx: &mut Context<Self>) {
        if let Some(Modal::CleanUp(clean_up)) = &mut self.modal
            && !clean_up.deleting
        {
            change(clean_up);
            clean_up.note = None;
            cx.notify();
        }
    }

    pub(super) fn pick_item(&mut self, key: &Key, cx: &mut Context<Self>) {
        self.change_clean_up(
            |clean_up| {
                if !clean_up.picked.remove(key) {
                    clean_up.picked.insert(key.clone());
                }
            },
            cx,
        );
    }

    /// Picks all that lose nothing, or lets go of them if they're all
    /// picked.
    pub(super) fn pick_safe(&mut self, cx: &mut Context<Self>) {
        self.change_clean_up(
            |clean_up| {
                let safe: Vec<Key> = clean_up
                    .items()
                    .iter()
                    .filter(|item| item.group() == Group::Safe)
                    .map(Item::key)
                    .collect();
                if safe.iter().all(|key| clean_up.picked.contains(key)) {
                    for key in &safe {
                        clean_up.picked.remove(key);
                    }
                } else {
                    clean_up.picked.extend(safe);
                }
            },
            cx,
        );
    }

    pub(super) fn delete_picked(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.modal_id;
        let Some(clean_up) = self.clean_up(id) else {
            return;
        };
        let picked: Vec<Item> = clean_up.picked().cloned().collect();
        if picked.is_empty() || clean_up.deleting {
            return;
        }
        clean_up.deleting = true;
        clean_up.note = None;
        let with_branches = clean_up.with_branches;
        let sizes = clean_up.sizes.clone();
        let root = clean_up.project.clone();
        let staying = self.staying(&root);
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let (mut worktrees, mut freed) = (0, 0);
            let mut problems = Vec::new();
            let mut branches = Vec::new();
            // Those whose commits go are looked at first, so a worktree isn't
            // deleted for a branch that then has to stay.
            let commits_go = |item: &Item| with_branches && item.branch.is_some();
            let (task_root, task_staying) = (root.clone(), staying.clone());
            let (asked, mut going): (Vec<Item>, Vec<Item>) = picked
                .into_iter()
                .partition(|item| item.folder.is_some() && commits_go(item));
            let (asked, again) = cx
                .background_spawn(async move {
                    let again = cleanup::look_again(&task_root, &task_staying, &asked);
                    (asked, again)
                })
                .await;
            match again {
                Ok(again) => {
                    for (item, now) in asked.into_iter().zip(again) {
                        match now {
                            Some(Err(why)) => {
                                problems.push(format!("Kept the worktree {}: {why}.", item.name))
                            }
                            _ => going.push(item),
                        }
                    }
                }
                Err(error) if !asked.is_empty() => {
                    problems.push(format!("Kept the worktrees with a branch: {error:#}"))
                }
                Err(_) => {}
            }
            for item in going {
                let Some(folder) = &item.folder else {
                    branches.push(item);
                    continue;
                };
                match Self::remove_picked(&this, &root, &staying, &item, cx).await {
                    Ok(made) => {
                        worktrees += 1;
                        problems.extend(made.map(|name| super::commits_kept(&item.name, &name)));
                        freed += sizes.get(&folder.path).copied().unwrap_or(0);
                        if commits_go(&item) {
                            branches.push(item);
                        }
                    }
                    Err(why) => problems.push(format!("Kept the worktree {}: {why}.", item.name)),
                }
            }
            let (branches, kept) = cx
                .background_spawn(
                    async move { cleanup::delete_branches(&root, &staying, &branches) },
                )
                .await;
            problems.extend(kept);
            let _ = this.update(cx, |this, cx| {
                let mut lines = Vec::new();
                if worktrees + branches > 0 {
                    let freed = match freed {
                        0 => String::new(),
                        freed => format!(", freeing {}", file_size(freed)),
                    };
                    lines.push(format!("Deleted {}{freed}.", both(worktrees, branches)));
                }
                let is_error = !problems.is_empty();
                lines.append(&mut problems);
                let text: SharedString = lines.join("\n").into();
                if let Some(clean_up) = this.clean_up(id) {
                    clean_up.deleting = false;
                    clean_up.picked.clear();
                    clean_up.note = Some((text, is_error));
                    this.read_clean_up(cx);
                } else {
                    // The dialog was closed meanwhile.
                    this.notice = Some(Notice {
                        text,
                        is_error,
                        command: None,
                    });
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Deletes a picked worktree, if it's still as it was listed, or says
    /// why not. Returns the branch made for its commits, if one had to be. Git isn't forced, so it checks for changes itself as well.
    async fn remove_picked(
        this: &WeakEntity<Self>,
        root: &Path,
        staying: &Staying,
        item: &Item,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<String>, String> {
        const CLOSED: &str = "the window closed";
        let Some(folder) = &item.folder else {
            return Ok(None);
        };
        let path = &folder.path;
        let busy = this
            .update(cx, |this, cx| {
                let busy = this.busy_in(path, cx);
                if busy.is_none() {
                    this.removing.insert(path.clone());
                }
                busy
            })
            .map_err(|_| CLOSED)?;
        if let Some(busy) = busy {
            return Err(busy);
        }
        let result = Self::remove_checked(this, root, staying, item, path, cx).await;
        let _ = this.update(cx, |this, cx| {
            this.removing.remove(path);
            match &result {
                Ok(_) => this.worktree_deleted(root, path, cx),
                Err(_) => this.set_deleting(path, false, cx),
            }
        });
        result
    }

    /// The rest of [`Self::remove_picked`], once nothing was busy in it.
    pub(super) async fn remove_checked(
        this: &WeakEntity<Self>,
        root: &Path,
        staying: &Staying,
        item: &Item,
        path: &Path,
        cx: &mut AsyncWindowContext,
    ) -> Result<Option<String>, String> {
        const CHANGED: &str = "it has changed since it was listed";
        let (task_root, task_item, task_path) =
            (root.to_path_buf(), item.clone(), path.to_path_buf());
        let changed = cx
            .background_spawn(async move {
                let check = RemovalCheck::read(&task_root, &task_path);
                let listed = task_item.folder.as_ref().map(|f| f.only_here.as_slice());
                let listed = listed.unwrap_or_default();
                if let Some(reason) = in_use(&check) {
                    Some(reason)
                } else if only_here(check).iter().any(|file| !listed.contains(file)) {
                    Some("it has new files that are nowhere else".into())
                } else if midway(&task_path) || !task_item.is_as_listed(&task_root) {
                    Some(CHANGED.into())
                } else {
                    None
                }
            })
            .await;
        if let Some(changed) = changed {
            return Err(changed);
        }
        // Those checks can take a while, and something may have been started
        // or typed meanwhile. Nothing can be between this and the stop.
        let busy = this
            .update(cx, |this, cx| this.stops_in(path, cx))
            .map_err(|_| "the window closed")?;
        if let Some(busy) = busy {
            return Err(busy);
        }
        // Idle shells only, or it would have been in use.
        Self::stop_terminals(this, path, cx).await;
        let (task_root, task_item, task_path) =
            (root.to_path_buf(), item.clone(), path.to_path_buf());
        let staying = staying.clone();
        cx.background_spawn(async move {
            // On no branch, its commits go too, so what has them is looked
            // for again, and has to be there still once the folder is gone.
            if task_item.detached {
                let listed = std::slice::from_ref(&task_item);
                let again = cleanup::look_again(&task_root, &staying, listed)
                    .map_err(|error| format!("{error:#}"))?;
                let now = match again.into_iter().next().flatten() {
                    Some(now) => now?,
                    None => return Err(CHANGED.into()),
                };
                let (head, holds) = (&now.commit, &now.holds);
                return git::remove_detached(&task_root, &task_path, false, head, holds)
                    .map_err(|error| format!("{error:#}"));
            }
            // Once more, right before: Git looks for changed files itself,
            // but not for commits that would be on no branch.
            if !task_item.is_as_listed(&task_root) {
                return Err(CHANGED.into());
            }
            git::remove_worktree(&task_root, &task_path, false)
                .map(|()| None)
                .map_err(|error| format!("{error:#}"))
        })
        .await
    }

    pub(super) fn render_clean_up(
        &self,
        clean_up: &CleanUp,
        viewport_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let name = self
            .project(&clean_up.project)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let (worktrees, branches, theirs) = clean_up.counts();
        let hint =
            |text: SharedString, color| div().text_color(color).child(text).into_any_element();
        let body = match &clean_up.found {
            None => hint("Looking for what's finished…".into(), theme::muted()),
            Some(Err(error)) => hint(error.clone(), theme::red()),
            Some(Ok(found)) if found.is_empty() => {
                hint("Nothing to clean up.".into(), theme::muted())
            }
            Some(Ok(_)) => {
                let rows = clean_up.rows().len();
                // As tall as its rows, up to what the window leaves beside
                // the rest of the dialog. A half row says there are more.
                let room = (viewport_height - px(280.)).clamp(px(ROW * 2.5), px(ROW * 9.5));
                let list = uniform_list(
                    "clean-up",
                    rows,
                    cx.processor(|this, range: Range<usize>, _, cx| {
                        this.render_clean_up_rows(range, cx)
                    }),
                )
                .track_scroll(&clean_up.scroll)
                .h(px(ROW * rows as f32).min(room));
                scrolling(&clean_up.scroll, list)
                    .flex_none()
                    .into_any_element()
            }
        };
        let this = cx.entity().downgrade();
        div()
            .track_focus(&clean_up.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    this.close_modal(window, cx);
                    cx.stop_propagation();
                }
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
                            .child(format!("Clean up {name}")),
                    )
                    .child(div().text_color(theme::muted()).child(
                        "Delete worktrees and branches you're done with. Nothing on the \
                         remote is deleted.",
                    )),
            )
            .child(body)
            .when(theirs > 0, |el| {
                let label = match theirs {
                    1 => "Also delete the worktree's branch".to_string(),
                    n => format!("Also delete the worktrees' {n} branches"),
                };
                el.child(
                    div()
                        .debug_selector(|| "clean-up-with-branches".into())
                        .flex_none()
                        .child(
                            Checkbox::new("clean-up-with-branches")
                                .label(label)
                                .checked(clean_up.with_branches)
                                .small()
                                .on_change(move |checked, _, cx| {
                                    let checked = *checked;
                                    let _ = this.update(cx, |this, cx| {
                                        this.change_clean_up(|c| c.with_branches = checked, cx)
                                    });
                                }),
                        ),
                )
            })
            .when_some(clean_up.loss(), |el, loss| {
                el.child(
                    div()
                        .flex_none()
                        .text_xs()
                        .text_color(theme::yellow())
                        .child(loss),
                )
            })
            .when_some(clean_up.note.clone(), |el, (note, is_error)| {
                let color = if is_error {
                    theme::yellow()
                } else {
                    theme::green()
                };
                // Scrolls, so a long one can't push the buttons away.
                el.child(
                    div()
                        .id("clean-up-note")
                        .flex_shrink(1.)
                        .min_h_0()
                        .overflow_y_scroll()
                        .text_xs()
                        .text_color(color)
                        .child(note),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_none()
                    .justify_end()
                    .gap_2()
                    .child(
                        button("close-clean-up", "Close").on_click(
                            cx.listener(|this, _, window, cx| this.close_modal(window, cx)),
                        ),
                    )
                    .when(worktrees + branches > 0, |el| {
                        let label = if clean_up.deleting {
                            "Deleting…".to_string()
                        } else {
                            format!("Delete {}", both(worktrees, branches))
                        };
                        el.child(
                            danger_button("delete-picked", label)
                                .debug_selector(|| "delete-picked".into())
                                .bg(theme::selected())
                                .text_color(theme::text())
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.delete_picked(window, cx)
                                })),
                        )
                    }),
            )
            .into_any_element()
    }

    fn render_clean_up_rows(&self, range: Range<usize>, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let Some(Modal::CleanUp(clean_up)) = &self.modal else {
            return Vec::new();
        };
        let now = jiff::Zoned::now();
        let rows = clean_up.rows();
        range
            .filter_map(|ix| rows.get(ix))
            .map(|row| match row {
                Row::Heading(group, count) => {
                    self.render_clean_up_heading(clean_up, *group, *count, cx)
                }
                Row::Item(item) => self.render_clean_up_item(clean_up, item, &now, cx),
            })
            .collect()
    }

    fn render_clean_up_heading(
        &self,
        clean_up: &CleanUp,
        group: Group,
        count: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (title, about) = match group {
            Group::Safe => ("Safe to delete", "Already merged, so nothing is lost."),
            Group::Check => (
                "Check first",
                "Not merged, or has something that's nowhere else.",
            ),
            Group::InUse => (
                "In use",
                "Can't be deleted here. Commit or stop what's in them first.",
            ),
        };
        div()
            .h(px(ROW))
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(format!("{title} ({count})")),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::muted())
                            .truncate()
                            .child(about),
                    ),
            )
            .when(group == Group::Safe, |el| {
                let all = clean_up
                    .items()
                    .iter()
                    .filter(|item| item.group() == Group::Safe)
                    .all(|item| clean_up.picked.contains(&item.key()));
                let label = if all { "Select None" } else { "Select All" };
                el.child(
                    outlined_button("pick-safe", label)
                        .debug_selector(|| "pick-safe".into())
                        .on_click(cx.listener(|this, _, _, cx| this.pick_safe(cx))),
                )
            })
            .into_any_element()
    }

    fn render_clean_up_item(
        &self,
        clean_up: &CleanUp,
        item: &Item,
        now: &jiff::Zoned,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group = item.group();
        let can_pick = group != Group::InUse;
        let (status, color) = status(item);
        let kind = match (&item.folder, &item.branch) {
            (None, _) => "Branch only",
            (Some(_), Some(_)) => "Worktree and branch",
            (Some(_), None) if item.detached => "Worktree, on no branch",
            (Some(_), None) => "Worktree; another one needs its branch",
        };
        let mut about = vec![kind.to_string(), crate::history::when(item.used, now)];
        if let Some(folder) = &item.folder
            && let Some(size) = clean_up.sizes.get(&folder.path)
        {
            about.push(file_size(*size));
        }
        let full: SharedString = match &item.folder {
            Some(folder) => format!("{}\n{}", item.name, crate::paths::display(&folder.path)),
            None => item.name.clone(),
        }
        .into();
        let (key, selector) = (item.key(), item.name.clone());
        div()
            .id(scm_panel::identity_id("clean-up", &key))
            .debug_selector(move || format!("clean-up-{selector}"))
            .h(px(ROW))
            .w_full()
            .flex()
            .items_center()
            .gap_3()
            .px_2()
            .rounded_md()
            // The whole row is the button, so the box has no click of its
            // own.
            .child(
                Checkbox::new(scm_panel::identity_id("clean-up-box", &key))
                    .checked(can_pick && clean_up.picked.contains(&key))
                    .disabled(!can_pick)
                    .small()
                    .tab_stop(false),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .truncate()
                            .when(!can_pick, |el| el.text_color(theme::muted()))
                            .child(item.name.clone()),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme::faint())
                            .truncate()
                            .child(about.join(" · ")),
                    ),
            )
            .child(
                div()
                    .flex_none()
                    .max_w(px(230.))
                    .truncate()
                    .text_xs()
                    .text_color(color)
                    .child(status),
            )
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(full.clone()).build(window, cx)
            })
            .when(can_pick, |el| {
                el.cursor_pointer()
                    .hover(|s| s.bg(theme::hover()))
                    .on_click(cx.listener(move |this, _, _, cx| this.pick_item(&key, cx)))
            })
            .into_any_element()
    }
}

/// The one thing to know about an item, and its colour.
fn status(item: &Item) -> (String, gpui::Hsla) {
    let folder = item.folder.as_ref();
    if let Some(reason) = folder.and_then(|folder| folder.in_use.clone()) {
        return (reason, theme::yellow());
    }
    if let Some([first, more @ ..]) = folder.map(|folder| folder.only_here.as_slice()) {
        let more = match more.len() {
            0 => String::new(),
            n => format!(" and {n} more"),
        };
        return (format!("only here: {first}{more}"), theme::yellow());
    }
    match (&item.in_base, item.unpushed) {
        (Some(_), _) if folder.is_some_and(|folder| folder.untouched == Some(true)) => {
            ("nothing committed yet".into(), theme::faint())
        }
        (Some(_), _) if folder.is_some_and(|folder| folder.untouched.is_none()) => {
            ("merged, or not started".into(), theme::muted())
        }
        (Some(base), _) => (format!("already in {base}"), theme::green()),
        (None, Some(0)) => ("not merged".into(), theme::muted()),
        (None, Some(n)) => (plural(n, "unpushed commit"), theme::yellow()),
        (None, None) => ("couldn't be checked".into(), theme::yellow()),
    }
}
