//! The sidebar's headings that stay at the top while their part of the list
//! scrolls by: the owner's line, and under it the project's, so what's on
//! screen is always named. The diff's file headers do the same.

use std::path::Path;

use gpui::{AnyElement, AvailableSpace, Context, Pixels, canvas, div, point, prelude::*, px, size};

use super::{Project, Workspace};
use crate::theme;

/// The room above an owner's line in the list, so it's nearer its own
/// projects than the ones above, and what's left of it once it's stuck.
const OWNER_GAP: Pixels = px(20.);
const STUCK_OWNER_GAP: Pixels = px(4.);
/// The room above a project's header in the list. Stuck, it has none.
pub(super) const PROJECT_GAP: Pixels = px(8.);

/// What the list holds, in order: its children, so the scroll handle knows
/// where each one is.
enum Entry<'a> {
    Owner(Option<&'a str>),
    Project(usize, &'a Project),
}

/// A heading stuck to the top, and where the next thing starts that pushes
/// it out, if there is one: how far down the list's box, as scrolled.
struct Stuck {
    heading: AnyElement,
    end: Option<Pixels>,
}

impl Workspace {
    fn sidebar_entries(&self) -> Vec<Entry<'_>> {
        let groups = self.projects_by_owner();
        // With nothing on GitHub there's nothing to tell apart.
        let on_github = groups.iter().any(|group| group.owner.is_some());
        let mut entries = Vec::new();
        let only_starred = self.config.layout.starred;
        for mut group in groups {
            if only_starred {
                let any = |project| self.listed_worktrees(project).next().is_some();
                group.projects.retain(|&(_, project)| any(project));
                if group.projects.is_empty() {
                    continue;
                }
            }
            if on_github {
                entries.push(Entry::Owner(group.owner));
            }
            let projects = group.projects.into_iter();
            entries.extend(projects.map(|(ix, project)| Entry::Project(ix, project)));
        }
        entries
    }

    /// The projects listed, for tests.
    #[cfg(test)]
    pub(super) fn sidebar_roots(&self) -> Vec<std::path::PathBuf> {
        let entries = self.sidebar_entries().into_iter();
        let root = |entry| match entry {
            Entry::Project(_, project) => Some(project.root.clone()),
            Entry::Owner(_) => None,
        };
        entries.filter_map(root).collect()
    }

    /// The owners and projects, for the scrolling list.
    pub(super) fn render_sidebar_entries(&self, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.sidebar_entries()
            .into_iter()
            .map(|entry| match entry {
                Entry::Owner(owner) => div()
                    .pt(OWNER_GAP)
                    .child(self.render_owner(owner))
                    .into_any_element(),
                Entry::Project(ix, project) if project.is_folder() => {
                    self.render_folder(ix, project, cx).into_any_element()
                }
                Entry::Project(ix, project) => {
                    self.render_project(ix, project, cx).into_any_element()
                }
            })
            .collect()
    }

    /// How far down the list's box one of its children is, as scrolled, top
    /// and bottom. They're from this frame once the list is laid out.
    fn entry_span(&self, ix: usize) -> Option<(Pixels, Pixels)> {
        let scroll = &self.sidebar_scroll;
        let bounds = scroll.bounds_for_item(ix)?;
        let moved = scroll.offset().y - scroll.bounds().top();
        Some((bounds.top() + moved, bounds.bottom() + moved))
    }

    /// The owner whose projects are at the top, once their line in the list
    /// has reached it.
    fn stuck_owner(&self, entries: &[Entry]) -> Option<Stuck> {
        let mut stuck = None;
        let mut end = None;
        for (ix, entry) in entries.iter().enumerate() {
            let &Entry::Owner(owner) = entry else {
                continue;
            };
            let top = self.entry_span(ix)?.0 + OWNER_GAP - STUCK_OWNER_GAP;
            if top >= px(0.) {
                end = Some(top);
                break;
            }
            stuck = Some(owner);
        }
        let owner = stuck?;
        let name = owner.unwrap_or("none").to_string();
        let heading = stuck_heading()
            .debug_selector(move || format!("stuck-owner-{name}"))
            .pt(STUCK_OWNER_GAP)
            .pb_1()
            .child(self.render_owner(owner))
            .into_any_element();
        Some(Stuck { heading, end })
    }

    /// The open project whose worktrees are at `line`, the bottom of the
    /// stuck owner, once its header in the list has gone above that.
    fn stuck_project(
        &self,
        entries: &[Entry],
        line: Pixels,
        cx: &mut Context<Self>,
    ) -> Option<Stuck> {
        let (ix, project, bottom) = entries.iter().enumerate().find_map(|(entry_ix, entry)| {
            let &Entry::Project(ix, project) = entry else {
                return None;
            };
            let (top, bottom) = self.entry_span(entry_ix)?;
            // A folder is a row by itself: nothing under it scrolls by.
            let stuck = top + PROJECT_GAP < line
                && bottom > line
                && !project.is_folder()
                && self.is_open(project);
            stuck.then_some((ix, project, bottom))
        })?;
        let name = project.name.clone();
        let heading = stuck_heading()
            .debug_selector(move || format!("stuck-project-{name}"))
            .id(("stuck-project", ix))
            .child(self.render_project_header(project, Some(line), cx))
            .into_any_element();
        Some(Stuck {
            heading,
            end: Some(bottom),
        })
    }

    /// Draws the stuck headings over the list, which goes before this: which
    /// they are, and where, depends on how it was just laid out.
    pub(super) fn render_stuck_headings(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let workspace = cx.entity().downgrade();
        canvas(
            move |bounds, window, cx| {
                let room = size(
                    AvailableSpace::Definite(bounds.size.width),
                    AvailableSpace::MinContent,
                );
                let stuck = workspace.update(cx, |this, cx| {
                    let entries = this.sidebar_entries();
                    // Measured in here, as the project goes under it. That's
                    // fine as nothing in an owner's line reads the workspace.
                    let owner = this.stuck_owner(&entries).map(|mut stuck| {
                        let height = stuck.heading.layout_as_root(room, window, cx).height;
                        (stuck, height)
                    });
                    let line = owner.as_ref().map_or(px(0.), |(_, height)| *height);
                    (owner, line, this.stuck_project(&entries, line, cx))
                });
                let Ok((owner, line, project)) = stuck else {
                    return Vec::new();
                };
                let project = project.map(|mut stuck| {
                    let height = stuck.heading.layout_as_root(room, window, cx).height;
                    (stuck, height)
                });
                // The owner last: a project pushed out goes behind it.
                let mut headings = Vec::new();
                for (stuck, line) in [(project, line), (owner, px(0.))] {
                    let Some((Stuck { mut heading, end }, height)) = stuck else {
                        continue;
                    };
                    let top = end.map_or(line, |end| line.min(end - height));
                    heading.prepaint_at(bounds.origin + point(px(0.), top), window, cx);
                    headings.push(heading);
                }
                headings
            },
            |_, headings, window, cx| {
                for mut heading in headings {
                    heading.paint(window, cx);
                }
            },
        )
        .absolute()
        .inset_0()
    }

    /// Scrolls so that a project's header in the list is at `line`, where
    /// its stuck one was. Folding a project from there would otherwise leave
    /// the list somewhere further down, with the project out of sight.
    pub(super) fn scroll_to_project(&self, root: &Path, line: Pixels) {
        let entries = self.sidebar_entries();
        let ix = entries
            .iter()
            .position(|entry| matches!(entry, Entry::Project(_, p) if p.root == root));
        if let Some((top, _)) = ix.and_then(|ix| self.entry_span(ix)) {
            let mut offset = self.sidebar_scroll.offset();
            offset.y += line - (top + PROJECT_GAP);
            self.sidebar_scroll.set_offset(offset);
        }
    }
}

/// What a stuck heading sits on: as wide as the list, hiding the rows that
/// go beneath it and keeping clicks from them. The wheel still scrolls them.
fn stuck_heading() -> gpui::Div {
    div()
        .block_mouse_except_scroll()
        .w_full()
        .px_2()
        .bg(theme::sidebar_bg())
}
