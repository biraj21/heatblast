//! Starred worktrees, and the button in the sidebar's heading that hides the
//! others. The list is otherwise the same, so each is still under its owner
//! and project, and starring one moves nothing.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gpui::{Context, prelude::*};

use super::{Project, Workspace, Worktree, corner_dot, icon_button_tinted};
use crate::terminal::status::Heat;
use crate::{icons::Icon, theme};

impl Workspace {
    pub(super) fn is_starred(&self, project: &Project, worktree: &Path) -> bool {
        if project.is_folder() {
            return self.config.folder(&project.root).is_some_and(|f| f.starred);
        }
        self.config
            .project(&project.root)
            .is_some_and(|p| p.starred.contains(worktree))
    }

    /// A project's worktrees that the sidebar lists, each with its place
    /// among them all: every one, or only the starred.
    pub(super) fn listed_worktrees<'a>(
        &'a self,
        project: &'a Project,
    ) -> impl Iterator<Item = (usize, &'a Worktree)> {
        let all = !self.config.layout.starred;
        let worktrees = project.worktrees.iter().enumerate();
        worktrees.filter(move |(_, w)| all || self.is_starred(project, &w.entry.path))
    }

    /// Whether a project's worktrees show under its name. With only the
    /// starred listed, projects start open and fold separately: a project
    /// kept folded for its many worktrees still shows the few starred, and
    /// opening it there doesn't open it in the full list.
    pub(super) fn is_open(&self, project: &Project) -> bool {
        if self.config.layout.starred {
            !self.starred_folded.contains(&project.root)
        } else {
            project.expanded
        }
    }

    /// Opens or folds a project where it's clicked, and says if it's open.
    pub(super) fn toggle_open(&mut self, root: &Path, cx: &mut Context<Self>) -> bool {
        let Some(open) = self.project(root).map(|project| !self.is_open(project)) else {
            return false;
        };
        if !self.config.layout.starred {
            self.set_expanded(root, open, cx);
            return open;
        }
        if open {
            self.starred_folded.remove(root);
        } else {
            self.starred_folded.insert(root.to_path_buf());
        }
        cx.notify();
        open
    }

    pub(super) fn toggle_star(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        // The config is JSON, which can't hold such a path: saving it would
        // fail, and every other setting with it.
        if worktree.to_str().is_none() {
            self.show_error("Can't star this worktree: its path isn't valid UTF-8.");
            cx.notify();
            return;
        }
        let Some(root) = self.project_of(worktree).map(Path::to_path_buf) else {
            return;
        };
        if let Some(folder) = self.config.folder_mut(&root) {
            folder.starred = !folder.starred;
            self.save_config(cx);
        } else if let Some(project) = self.config.project_mut(&root) {
            if !project.starred.remove(worktree) {
                project.starred.insert(worktree.to_path_buf());
            }
            self.save_config(cx);
        }
        // Unstarred while only those are listed, its row goes without saying
        // that the menu it was done from closed.
        self.worktree_menu.take_if(|path| path == worktree);
        cx.notify();
    }

    /// Takes the star off a worktree that's gone, so another made at the
    /// same path later doesn't start with it.
    pub(super) fn forget_star(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        let mut starred = false;
        for project in &mut self.config.projects {
            starred |= project.starred.remove(worktree);
        }
        if starred {
            self.save_config(cx);
        }
    }

    /// Takes the stars off worktrees removed while the app was closed, once
    /// Git has first `listed` the project's. Only then: later on, another
    /// copy of Heatblast may have starred one made since a list was read.
    pub(super) fn forget_old_stars(
        &mut self,
        root: &Path,
        listed: &HashSet<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        let Some(project) = self.config.project_mut(root) else {
            return;
        };
        let before = project.starred.len();
        project.starred.retain(|path| listed.contains(path));
        if project.starred.len() != before {
            self.save_config(cx);
        }
    }

    /// Lists only the starred worktrees, or every project again.
    pub(super) fn show_starred(&mut self, starred: bool, cx: &mut Context<Self>) {
        if self.config.layout.starred != starred {
            self.config.layout.starred = starred;
            self.starred_switched();
            self.save_config(cx);
            cx.notify();
        }
    }

    /// The sidebar now shows the other list, by a click here or a config
    /// saved by another copy of Heatblast: it goes back to where that one
    /// was scrolled to.
    pub(super) fn starred_switched(&mut self) {
        self.starred_folded.clear();
        std::mem::swap(&mut self.sidebar_scroll, &mut self.other_scroll);
    }

    /// The button that does, with a dot when an agent in a worktree it hides
    /// finished or needs you.
    pub(super) fn render_starred_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let on = self.config.layout.starred;
        let hidden = on
            && self
                .projects
                .iter()
                .flat_map(|project| project.worktrees.iter().map(move |w| (project, w)))
                .map(|(project, w)| (project, &w.entry.path))
                .any(|(project, path)| {
                    let flame = self.flame_in(path, cx);
                    flame.is_some_and(|(heat, _)| heat >= Heat::Done)
                        && !self.is_starred(project, path)
                });
        let (color, tip) = match (on, hidden) {
            (false, _) => (theme::muted(), "Show only starred worktrees"),
            (true, false) => (theme::yellow(), "Show all worktrees"),
            (true, true) => (
                theme::yellow(),
                "Show all worktrees: one that isn't starred needs a look",
            ),
        };
        icon_button_tinted("show-starred", Icon::Star, None, color)
            .debug_selector(|| "show-starred".into())
            .relative()
            .when(on, |el| el.bg(theme::selected()))
            .when(hidden, |el| {
                el.child(corner_dot(theme::yellow()).debug_selector(|| "hidden-needs-look".into()))
            })
            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(tip).build(window, cx))
            .on_click(cx.listener(move |this, _, _, cx| this.show_starred(!on, cx)))
    }

    /// What to say when the list of starred worktrees has none.
    pub(super) fn no_starred_hint(&self) -> &'static str {
        // At launch, Git hasn't listed the worktrees yet.
        let loading = self.projects.iter().any(|project| {
            let config = self.config.project(&project.root);
            !project.loaded && config.is_some_and(|p| !p.starred.is_empty())
        });
        if loading {
            "Loading…"
        } else {
            "No starred worktrees. Right-click a worktree in the full list to star it."
        }
    }
}
