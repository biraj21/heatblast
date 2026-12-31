//! Renaming a worktree, which means renaming its branch: that's the name a
//! worktree goes by. Its folder stays where it is, and everything open in
//! it is known by that, so nothing there stops or closes. The name is typed
//! in the worktree's row, as a file's is in the tree.

use std::path::{Path, PathBuf};

use gpui::{Context, Entity, Focusable as _, SharedString, Subscription, Window, prelude::*};

use super::{Notice, Workspace, Worktree};
use crate::git::{self, BranchRenamed};
use crate::text_input::{TextInput, TextInputEvent};

/// A worktree's new name being typed in its row.
pub(super) struct Renaming {
    worktree: PathBuf,
    /// The branch it was on when this began, which is the one renamed.
    branch: String,
    pub(super) input: Entity<TextInput>,
    /// What was wrong with the name, once it was tried.
    pub(super) error: Option<SharedString>,
    /// Git is renaming it.
    busy: bool,
    _subscriptions: [Subscription; 2],
}

impl Workspace {
    /// The branch Rename would rename: none for the main worktree, whose
    /// branch is often the one everything else starts from, one that's gone,
    /// or a detached one, which has no name to change.
    pub(super) fn branch_to_rename(worktree: &Worktree) -> Option<&String> {
        let entry = &worktree.entry;
        entry
            .branch
            .as_ref()
            .filter(|_| !entry.is_main && worktree.is_live())
    }

    /// What's being typed in `worktree`'s row, if its name is.
    pub(super) fn renaming_of(&self, worktree: &Path) -> Option<&Renaming> {
        self.renaming.as_ref().filter(|r| r.worktree == worktree)
    }

    /// Rename: the worktree's name becomes a field, all of it picked.
    pub(super) fn start_rename(
        &mut self,
        worktree: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // One Git is renaming can't be given up: its answer is on the way.
        if self.renaming.as_ref().is_some_and(|r| r.busy)
            || self.removing.contains(worktree)
            || self.deleting.contains(worktree)
        {
            return;
        }
        let Some(branch) = self
            .worktree(worktree)
            .and_then(Self::branch_to_rename)
            .cloned()
        else {
            return;
        };
        let input = cx.new(|cx| {
            let mut input = TextInput::new("", cx).compact();
            input.set_text(branch.as_str(), cx);
            input.select(0..branch.len(), cx);
            input
        });
        let focus = input.read(cx).focus_handle(cx);
        let events = cx.subscribe_in(&input, window, |this, _, event, window, cx| match event {
            TextInputEvent::Submit => this.commit_rename(window, cx),
            // Once Git has it, it's too late to call off, and Push has to
            // know it's under way.
            TextInputEvent::Cancel if this.renaming.as_ref().is_some_and(|r| r.busy) => {}
            TextInputEvent::Cancel => this.end_rename(window, cx),
            TextInputEvent::Changed => this.set_rename_error(None, cx),
        });
        // As in the file tree, clicking away keeps what was typed, unless
        // it's known not to do, and switching to another app isn't that.
        let blur = cx.on_blur(&focus, window, |this, window, cx| {
            let Some(renaming) = &this.renaming else {
                return;
            };
            if renaming.busy || !window.is_window_active() {
                return;
            }
            if renaming.error.is_some() {
                this.end_rename(window, cx);
            } else {
                this.commit_rename(window, cx);
            }
        });
        self.renaming = Some(Renaming {
            worktree: worktree.to_path_buf(),
            branch,
            input,
            error: None,
            busy: false,
            _subscriptions: [events, blur],
        });
        // The row has no menu while it's typed in, so it doesn't say that the
        // one this was picked from closed.
        self.worktree_menu.take_if(|path| path == worktree);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Whether Git is renaming `worktree`'s branch now.
    pub(super) fn is_being_renamed(&self, worktree: &Path) -> bool {
        self.renaming_of(worktree).is_some_and(|r| r.busy)
    }

    /// Closes the field. The keyboard goes back to the shown tab, unless a
    /// click already took it elsewhere.
    fn end_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.take() else {
            return;
        };
        if renaming.input.read(cx).focus_handle(cx).is_focused(window) {
            window.focus(&self.fallback_focus(cx), cx);
        }
        cx.notify();
    }

    fn set_rename_error(&mut self, error: Option<SharedString>, cx: &mut Context<Self>) {
        let Some(renaming) = &mut self.renaming else {
            return;
        };
        renaming
            .input
            .update(cx, |input, cx| input.set_invalid(error.is_some(), cx));
        renaming.error = error;
        cx.notify();
    }

    /// Enter: has Git rename the branch. Nothing typed, or the name it has,
    /// just closes the field.
    pub(super) fn commit_rename(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(renaming) = self.renaming.as_mut().filter(|r| !r.busy) else {
            return;
        };
        let new = renaming.input.read(cx).text().trim().to_string();
        let (path, old) = (renaming.worktree.clone(), renaming.branch.clone());
        let root = self.project_of(&path).map(Path::to_path_buf);
        let Some(root) = root.filter(|_| !new.is_empty() && new != old) else {
            self.end_rename(window, cx);
            return;
        };
        // The push sets the upstream of the branch by the name it began with.
        if self.pushing.contains(&path) {
            let wait = "it's being pushed, so try again after that";
            self.rename_failed(&path, &old, &new, wait.into(), window, cx);
            return;
        }
        if let Some(renaming) = &mut self.renaming {
            renaming.busy = true;
        }
        cx.notify();
        cx.spawn_in(window, async move |this, cx| {
            let task = (root.clone(), path.clone(), old.clone(), new.clone());
            let result = cx
                .background_spawn(async move {
                    let (root, path, old, new) = task;
                    git::rename_branch(&root, &path, &old, &new)
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(renamed) => {
                    if this.renaming_of(&path).is_some() {
                        this.end_rename(window, cx);
                    }
                    this.renamed(&root, &path, &old, &new, renamed, cx);
                }
                Err(error) => {
                    this.rename_failed(&path, &old, &new, format!("{error:#}"), window, cx);
                }
            });
        })
        .detach();
    }

    /// Says why under the field, which stays to fix it. If it was clicked
    /// away from, there's none to fix: a notice says it.
    fn rename_failed(
        &mut self,
        worktree: &Path,
        old: &str,
        new: &str,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let typing = self
            .renaming_of(worktree)
            .is_some_and(|r| r.input.read(cx).focus_handle(cx).is_focused(window));
        if typing {
            if let Some(renaming) = &mut self.renaming {
                renaming.busy = false;
            }
            self.set_rename_error(Some(error.into()), cx);
            return;
        }
        if self.renaming_of(worktree).is_some() {
            self.renaming = None;
        }
        self.show_error(format!("Couldn't rename {old} to {new}: {error}"));
        cx.notify();
    }

    /// The branch has its new name: so do its row, before Git is asked
    /// again, and the project's base branch, if that's what it was.
    fn renamed(
        &mut self,
        root: &Path,
        worktree: &Path,
        old: &str,
        new: &str,
        renamed: BranchRenamed,
        cx: &mut Context<Self>,
    ) {
        let project = self.projects.iter_mut().find(|p| p.root == root);
        let entry = project
            .and_then(|p| p.worktrees.iter_mut().find(|w| w.entry.path == worktree))
            .map(|w| &mut w.entry);
        if let Some(entry) = entry.filter(|entry| entry.branch.as_deref() == Some(old)) {
            entry.branch = Some(new.to_string());
        }
        if let Some(config) = self.config.project_mut(root)
            // Picked here it's a full ref, but a short name does too.
            && config.base_branch.as_deref().is_some_and(|base| {
                base.strip_prefix("refs/heads/").unwrap_or(base) == old
            })
        {
            config.base_branch = Some(format!("refs/heads/{new}"));
            self.save_config(cx);
        }
        // What a push would send is by its name, and with the row already
        // changed, reading the project won't see that it did.
        self.refresh_worktree(worktree.to_path_buf(), None);
        self.refresh_project(root, cx);
        let mut said = Vec::new();
        if !renamed.lost.is_empty() {
            said.push(format!(
                "Couldn't record {new} as what {} started from, so changes there are compared \
                 with the project's base branch.",
                renamed.lost.join(", ")
            ));
        }
        if renamed.on_origin {
            said.push(format!(
                "Renamed {old} to {new} on this computer only. origin still has {old}, and any \
                 pull request stays on it. Push sends {new} there beside it."
            ));
        }
        if !said.is_empty() {
            self.notice = Some(Notice {
                text: said.join(" ").into(),
                is_error: !renamed.lost.is_empty(),
                command: None,
            });
        }
        cx.notify();
    }
}
