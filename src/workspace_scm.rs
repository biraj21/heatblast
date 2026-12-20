//! The CHANGES panel and what it does.
//!
//! One list, top to bottom: Merge Changes (only while there are conflicts),
//! Staged Changes and Changes as trees, then everything since the branch
//! the worktree was made from as a flat list. Each part folds away.
//!
//! Actions run in the background, one at a time per worktree, in the order
//! asked. Their files show as pending until a read that started after the
//! action lands; a read that started before it is thrown away, so rows
//! never jump back to how they were. Discard asks first and puts a copy of
//! what it overwrites in the Trash; staging a file that still has conflict
//! markers asks too.

use std::collections::{BTreeSet, VecDeque};

use super::*;
use crate::scm::{self, Discard, HunkAction, Section};
use gpui::WeakEntity;

/// A part of the CHANGES panel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) enum Part {
    Merge,
    Staged,
    Unstaged,
    Since,
}

impl Part {
    fn of(section: Section) -> Self {
        match section {
            Section::Staged => Part::Staged,
            Section::Unstaged => Part::Unstaged,
        }
    }
}

/// One row of the CHANGES panel.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PanelRow {
    Header(Part),
    /// A file with conflicts, by its place in the status's list.
    Conflict(usize),
    Folder {
        section: Section,
        path: PathBuf,
        label: String,
        depth: usize,
        expanded: bool,
    },
    /// A staged or unstaged file, by its place in the Changes tab's files.
    File {
        file: usize,
        depth: usize,
    },
    /// A file changed since the branch it was made from, by its place in
    /// the review's files.
    Since(usize),
    /// Why a part has no rows.
    Empty(SharedString),
}

/// Something to do to the worktree's files.
#[derive(Clone, Debug)]
pub(super) enum Action {
    Stage(Vec<PathBuf>),
    Unstage(Vec<PathBuf>),
    Discard(Vec<Discard>),
    /// Commits what's staged with this message. In the queue like the rest,
    /// so nothing staged while its hooks run slips into it.
    Commit(String),
    Hunk {
        file: scm::HunkFile,
        action: HunkAction,
        hunk: diff::Hunk,
        ix: usize,
        /// Only these changed lines of it, by their place in the hunk.
        picked: Option<BTreeSet<usize>>,
    },
}

/// Lines picked in the Changes tab, all in one hunk, to stage, unstage or
/// discard on their own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Picked {
    pub(super) path: PathBuf,
    pub(super) section: Section,
    pub(super) hunk: usize,
    /// The hunk's [`diff::Hunk::digest`]: a pick outlives a read only while
    /// its hunk reads exactly the same.
    digest: u64,
    pub(super) lines: BTreeSet<usize>,
    /// Where a Shift-click range starts.
    anchor: usize,
}

/// Which files of a part an action is for.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Target {
    All,
    Folder(PathBuf),
    File(PathBuf),
}

impl Target {
    fn covers(&self, path: &Path) -> bool {
        match self {
            Target::All => true,
            Target::Folder(folder) => path.starts_with(folder),
            Target::File(file) => path == file,
        }
    }
}

/// The CHANGES panel's state for one worktree.
#[derive(Default)]
pub(super) struct ScmState {
    pub(super) status: scm::Status,
    /// Folders closed in the Staged and Changes trees.
    collapsed: [HashSet<PathBuf>; 2],
    folded: HashSet<Part>,
    pub(super) rows: Rc<Vec<PanelRow>>,
    pub(super) scroll: UniformListScrollHandle,
    queue: VecDeque<Action>,
    /// An action is running; reads wait for it.
    pub(super) running: bool,
    /// Actions finished, so a read that started before one is thrown away.
    pub(super) actions_done: u64,
    /// Files with an action queued or running, or done and not read since.
    pending: HashSet<(Part, PathBuf)>,
    /// Lines picked in the Changes tab.
    pub(super) picked: Option<Picked>,
    /// Files with uncommitted changes, each counted once however many
    /// parts it's in, conflicts included: the Changes tab's count.
    pub(super) changed_files: usize,
}

impl ScmState {
    fn collapsed(&self, section: Section) -> &HashSet<PathBuf> {
        &self.collapsed[section as usize]
    }

    fn collapsed_mut(&mut self, section: Section) -> &mut HashSet<PathBuf> {
        &mut self.collapsed[section as usize]
    }

    /// How many actions wait behind the one running.
    #[cfg(test)]
    pub(super) fn queued(&self) -> usize {
        self.queue.len()
    }

    pub(super) fn is_pending(&self, part: Part, path: &Path) -> bool {
        !self.pending.is_empty() && self.pending.contains(&(part, path.to_path_buf()))
    }

    /// A read landed: what's pending is now shown as it is, unless more is
    /// still to come. Picked lines stay only while their hunk is unchanged.
    pub(super) fn read_landed(&mut self, local: &DiffState) {
        if !self.running && self.queue.is_empty() {
            self.pending.clear();
        }
        let mut files: HashSet<&Path> = local.files.iter().map(|f| f.path.as_path()).collect();
        files.extend(self.status.conflicts.iter().map(|c| c.path.as_path()));
        self.changed_files = files.len();
        if let Some(picked) = &self.picked
            && picked_hunk(local, picked).is_none()
        {
            self.picked = None;
        }
    }

    /// The lines picked in hunk `h` of file `f` of the Changes tab, if any.
    pub(super) fn picked_in(&self, local: &DiffState, f: usize, h: usize) -> Option<&Picked> {
        let picked = self.picked.as_ref()?;
        let file = local.files.get(f)?;
        (picked.hunk == h && picked.path == file.path && picked.section == section_of(local, f))
            .then_some(picked)
    }
}

/// Which part of the Changes tab file `f` is in.
pub(super) fn section_of(local: &DiffState, f: usize) -> Section {
    if f < local.staged {
        Section::Staged
    } else {
        Section::Unstaged
    }
}

/// Where the picked lines' hunk is now: its file's place and the hunk, if
/// it still reads as it did.
fn picked_hunk<'a>(local: &'a DiffState, picked: &Picked) -> Option<(usize, &'a diff::Hunk)> {
    let range = match picked.section {
        Section::Staged => 0..local.staged,
        Section::Unstaged => local.staged..local.files.len(),
    };
    let f = range.into_iter().find(|&f| {
        local
            .files
            .get(f)
            .is_some_and(|file| file.path == picked.path)
    })?;
    let hunk = local.files[f].hunks.get(picked.hunk)?;
    (hunk.digest == picked.digest).then_some((f, hunk))
}

/// The panel's rows, from what was read.
pub(super) fn panel_rows(scm: &ScmState, local: &DiffState, since: &DiffState) -> Vec<PanelRow> {
    let mut rows = Vec::new();
    let conflicts = scm.status.conflicts.len();
    if conflicts > 0 {
        rows.push(PanelRow::Header(Part::Merge));
        if !scm.folded.contains(&Part::Merge) {
            rows.extend((0..conflicts).map(PanelRow::Conflict));
        }
    }
    let files = &local.files[..];
    let staged = local.staged.min(files.len());
    let tree = |rows: &mut Vec<PanelRow>, section: Section, range: Range<usize>| {
        let offset = range.start;
        for row in change_tree::rows(&files[range], scm.collapsed(section)) {
            rows.push(match row {
                ChangeRow::Folder {
                    path,
                    label,
                    depth,
                    expanded,
                } => PanelRow::Folder {
                    section,
                    path,
                    label,
                    depth,
                    expanded,
                },
                ChangeRow::File { file, depth } => PanelRow::File {
                    file: file + offset,
                    depth,
                },
            });
        }
    };
    if staged > 0 {
        rows.push(PanelRow::Header(Part::Staged));
        if !scm.folded.contains(&Part::Staged) {
            tree(&mut rows, Section::Staged, 0..staged);
        }
    }
    rows.push(PanelRow::Header(Part::Unstaged));
    if !scm.folded.contains(&Part::Unstaged) {
        if files.len() > staged {
            tree(&mut rows, Section::Unstaged, staged..files.len());
        } else if staged == 0 && conflicts == 0 {
            rows.push(PanelRow::Empty("Nothing uncommitted.".into()));
        }
    }
    rows.push(PanelRow::Header(Part::Since));
    if !scm.folded.contains(&Part::Since) {
        if let Some(error) = &since.error {
            rows.push(PanelRow::Empty(error.clone()));
            return rows;
        }
        if since.files.is_empty() {
            rows.push(PanelRow::Empty(
                format!("No changes since {}.", since.since()).into(),
            ));
        }
        rows.extend((0..since.files.len()).map(PanelRow::Since));
    }
    rows
}

impl Session {
    /// Rebuilds the CHANGES panel's rows after a read or a fold.
    pub(super) fn rebuild_panel(&mut self) {
        self.scm.rows = Rc::new(panel_rows(&self.scm, &self.local, &self.diff));
    }
}

impl Workspace {
    /// The changed files, each opening the diff at that file.
    /// Makes the selected worktree's commit message box, the first time
    /// it's shown.
    pub(super) fn ensure_commit_box(
        &mut self,
        worktree: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        if let Some((state, _)) = &session.commit_box {
            // Typed meanwhile: not the message just committed, so it's kept.
            if let Some(done) = session.commit_clear.take()
                && state.read(cx).value() == done.as_str()
            {
                state.update(cx, |state, cx| state.set_value("", window, cx));
            }
            return;
        }
        let shortcut = if cfg!(target_os = "macos") {
            "⌘Enter"
        } else {
            "Ctrl+Enter"
        };
        let state = cx.new(|cx| {
            TextareaState::new(window, cx)
                .auto_grow(2, 10)
                .placeholder(format!("Message ({shortcut} to commit)"))
        });
        let path = worktree.to_path_buf();
        let subscription =
            cx.subscribe_in(
                &state,
                window,
                move |this, _, event, window, cx| match event {
                    InputEvent::PressEnter {
                        secondary: true, ..
                    } => this.commit(&path, window, cx),
                    InputEvent::Change => cx.notify(),
                    _ => {}
                },
            );
        session.commit_box = Some((state, subscription));
    }

    /// Why the worktree can't be committed right now, or `None` if it can.
    fn cannot_commit(&self, worktree: &Path, cx: &App) -> Option<&'static str> {
        let session = self.sessions.get(worktree)?;
        let message = session
            .commit_box
            .as_ref()
            .map(|(state, _)| state.read(cx).value())
            .unwrap_or_default();
        if session.committing {
            Some("Committing…")
        } else if session.local.staged == 0
            // Finishing a merge needs nothing staged, once it's resolved.
            && !(session.scm.status.merging && session.scm.status.conflicts.is_empty())
        {
            Some("Stage changes to commit them")
        } else if message.trim().is_empty() {
            Some("Write a message to commit")
        } else {
            None
        }
    }

    /// Commits what's staged with the message typed. It waits in the
    /// worktree's queue behind anything being staged, and what's staged
    /// after waits for it. The message stays until the commit is made, so a
    /// failed one (a hook that refused it, say) loses nothing.
    pub(super) fn commit(&mut self, worktree: &Path, _: &mut Window, cx: &mut Context<Self>) {
        if self.cannot_commit(worktree, cx).is_some() {
            return;
        }
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let Some(message) = session
            .commit_box
            .as_ref()
            .map(|(state, _)| state.read(cx).value().to_string())
        else {
            return;
        };
        session.committing = true;
        self.queue_action(worktree, Action::Commit(message), Vec::new(), cx);
    }

    /// A commit queued by [`Self::commit`] finished.
    fn commit_done(&mut self, worktree: &Path, message: String, result: anyhow::Result<()>) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        session.committing = false;
        match result {
            Ok(()) => session.commit_clear = Some(message),
            Err(error) => {
                let name = self.worktree_title(worktree);
                log::warn!("couldn't commit in {name}: {error:#}");
                self.notice = Some(Notice {
                    text: format!("{name}: couldn't commit: {error:#}").into(),
                    is_error: true,
                    command: Some(git::commit_command(worktree, &message).into()),
                });
            }
        }
    }

    /// The message box and Commit button, above the changes.
    fn render_commit_box(&self, worktree: &Path, cx: &mut Context<Self>) -> Option<AnyElement> {
        let session = self.sessions.get(worktree)?;
        let (state, _) = session.commit_box.as_ref()?;
        let blocked = self.cannot_commit(worktree, cx);
        let label = if session.committing {
            "Committing…"
        } else {
            "Commit"
        };
        let path = worktree.to_path_buf();
        Some(
            div()
                .flex_none()
                .flex()
                .flex_col()
                .gap_2()
                .px_3()
                .pb_2()
                .child(Textarea::new(state).small())
                .child(
                    Button::new("commit")
                        .label(label)
                        .primary()
                        .small()
                        .w_full()
                        .disabled(blocked.is_some())
                        .when_some(blocked.filter(|_| !session.committing), |el, why| {
                            el.tooltip(why)
                        })
                        .on_click(
                            cx.listener(move |this, _, window, cx| this.commit(&path, window, cx)),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_changes_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let commit = self
            .selected
            .clone()
            .and_then(|path| self.render_commit_box(&path, cx));
        let list = self.render_changes_list(cx);
        match commit {
            Some(commit) => div()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .child(commit)
                .child(list)
                .into_any_element(),
            None => list,
        }
    }

    fn render_changes_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(path) = self.selected.clone() else {
            return sidebar_hint("Pick a worktree to see its changes.").into_any_element();
        };
        let Some(session) = self.sessions.get(&path) else {
            return sidebar_hint("Loading changes…").into_any_element();
        };
        let (diff, local) = (&session.diff, &session.local);
        let error = local.error.clone();
        if let Some(error) = error {
            return sidebar_hint(error)
                .text_color(theme::red())
                .into_any_element();
        }
        if !diff.loaded || !local.loaded {
            return sidebar_hint("Loading changes…").into_any_element();
        }
        let list_path = path.clone();
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when_some(diff.problem.clone(), |el, problem| {
                el.child(sidebar_hint(problem).text_color(theme::yellow()))
            })
            .child(
                uniform_list(
                    "changes-panel",
                    session.scm.rows.len(),
                    cx.processor(move |this, range: Range<usize>, _window, cx| {
                        this.render_panel_rows(&list_path, range, cx)
                    }),
                )
                .track_scroll(&session.scm.scroll)
                .flex_1()
                .pb_1(),
            )
            .into_any_element()
    }

    fn render_panel_rows(
        &self,
        path: &Path,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let Some(session) = self.sessions.get(path) else {
            return Vec::new();
        };
        let rows = session.scm.rows.clone();
        range
            .filter_map(|ix| rows.get(ix).map(|row| (ix, row)))
            .map(|(ix, row)| match row {
                PanelRow::Header(part) => self.render_panel_header(path, session, ix, *part, cx),
                PanelRow::Conflict(c) => self.render_conflict_row(path, session, ix, *c, cx),
                PanelRow::Folder {
                    section,
                    path: folder,
                    label,
                    depth,
                    expanded,
                } => self.render_folder_row(
                    path, session, ix, *section, folder, label, *depth, *expanded, cx,
                ),
                PanelRow::File { file, depth } => {
                    self.render_local_row(path, session, ix, *file, *depth, cx)
                }
                PanelRow::Since(file) => self.render_since_row(path, session, ix, *file, cx),
                PanelRow::Empty(text) => tree_row(("scm-row", ix), 1)
                    .text_color(theme::faint())
                    .child(text.clone())
                    .into_any_element(),
            })
            .collect()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_panel_header(
        &self,
        path: &Path,
        session: &Session,
        ix: usize,
        part: Part,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let (local, scm) = (&session.local, &session.scm);
        let staged = local.staged.min(local.files.len());
        let (title, count) = match part {
            Part::Merge => ("Merge Changes".to_string(), scm.status.conflicts.len()),
            Part::Staged => ("Staged Changes".to_string(), staged),
            Part::Unstaged => ("Changes".to_string(), local.files.len() - staged),
            Part::Since => (
                format!("Since {}", session.diff.since()),
                session.diff.files.len(),
            ),
        };
        let folded = scm.folded.contains(&part);
        let worktree = path.to_path_buf();
        let group: SharedString = format!("scm-header-{ix}").into();
        let buttons = match part {
            Part::Merge => vec![(Icon::Plus, "Stage All Merge Changes", Verb::Stage)],
            Part::Staged => vec![(Icon::Minus, "Unstage All", Verb::Unstage)],
            Part::Unstaged if count > 0 => vec![
                (Icon::Undo2, "Discard All Changes", Verb::Discard),
                (Icon::Plus, "Stage All Changes", Verb::Stage),
            ],
            _ => Vec::new(),
        };
        let since = session.diff.since().to_string();
        div()
            .id(("scm-row", ix))
            .group(group.clone())
            .h(px(22.))
            .w_full()
            .flex()
            .items_center()
            .gap_1()
            .pl(px(4.))
            .pr_2()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(tree_chevron(Some(!folded)))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::muted())
                    .child(match part {
                        Part::Since => format!("{title} · {}", plural(count, "file")),
                        _ => title,
                    }),
            )
            .children(self.row_buttons(
                path,
                ("scm-header-button", ix),
                &group,
                part,
                Target::All,
                &buttons,
                cx,
            ))
            .when(part != Part::Since, |el| {
                el.child(
                    div()
                        .flex_none()
                        .min_w(px(18.))
                        .px_1()
                        .rounded_full()
                        .bg(theme::hover())
                        .text_xs()
                        .text_color(theme::muted())
                        .flex()
                        .justify_center()
                        .child(count.to_string()),
                )
            })
            .when(part == Part::Since, |el| {
                el.tooltip(move |window, cx| {
                    gpui_component::tooltip::Tooltip::new(format!(
                        "Everything this worktree changed since it branched from {since}: \
                         commits and uncommitted edits"
                    ))
                    .build(window, cx)
                })
            })
            .on_click(cx.listener(move |this, _, _, cx| this.toggle_part(&worktree, part, cx)))
            .into_any_element()
    }

    /// The icon buttons at a row's right end, shown while it's hovered.
    #[allow(clippy::too_many_arguments)]
    fn row_buttons(
        &self,
        worktree: &Path,
        id: (&'static str, usize),
        group: &SharedString,
        part: Part,
        target: Target,
        buttons: &[(Icon, &'static str, Verb)],
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if buttons.is_empty() {
            return None;
        }
        let mut row = div()
            .flex_none()
            .flex()
            .items_center()
            .invisible()
            .group_hover(group.clone(), |s| s.visible());
        for (n, (icon, tip, verb)) in buttons.iter().copied().enumerate() {
            let (worktree, target) = (worktree.to_path_buf(), target.clone());
            row = row.child(
                div()
                    .id((id.0, id.1 * 4 + n))
                    .p(px(3.))
                    .rounded_sm()
                    .cursor_pointer()
                    .hover(|s| s.bg(theme::selected()))
                    .child(icon.sized(px(14.), theme::muted()))
                    .tooltip(move |window, cx| {
                        gpui_component::tooltip::Tooltip::new(tip).build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, window, cx| {
                        cx.stop_propagation();
                        this.act(&worktree, part, target.clone(), verb, window, cx)
                    })),
            );
        }
        Some(row.into_any_element())
    }

    /// At a file or folder row's right end, always shown: ticked when
    /// staged. Ticking stages it, unticking unstages it; Open and Discard
    /// stay in the row's menu.
    fn stage_checkbox(
        &self,
        worktree: &Path,
        ix: usize,
        section: Section,
        target: Target,
        pending: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let staged = section == Section::Staged;
        let (verb, tip) = if staged {
            (Verb::Unstage, "Unstage")
        } else {
            (Verb::Stage, "Stage")
        };
        let part = Part::of(section);
        let (workspace, worktree) = (cx.entity().downgrade(), worktree.to_path_buf());
        // Its own click never reaches the row, which would open the diff.
        div()
            .id(("scm-stage", ix))
            .flex_none()
            .flex()
            .items_center()
            .on_click(|_, _, cx| cx.stop_propagation())
            .child(
                Checkbox::new(("scm-stage-box", ix))
                    .checked(staged)
                    .disabled(pending)
                    .small()
                    .tab_stop(false)
                    .tooltip(tip)
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        let (worktree, target) = (worktree.clone(), target.clone());
                        let _ = workspace.update(cx, |this, cx| {
                            this.act(&worktree, part, target, verb, window, cx)
                        });
                    }),
            )
            .into_any_element()
    }

    fn render_conflict_row(
        &self,
        path: &Path,
        session: &Session,
        ix: usize,
        c: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(conflict) = session.scm.status.conflicts.get(c) else {
            return tree_row(("scm-row", ix), 1).into_any_element();
        };
        let group: SharedString = format!("scm-row-{ix}").into();
        let pending = session.scm.is_pending(Part::Merge, &conflict.path);
        let (worktree, file) = (path.to_path_buf(), conflict.path.clone());
        let describe = conflict.describe();
        let folder = conflict
            .path
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();
        tree_row(("scm-row", ix), 1)
            .group(group.clone())
            .pr_2()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(file_icons::file_icon(&conflict.path))
            .child(
                // Shrinks before the counts and letter do; the folder,
                // starting from nothing, gives way first.
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(if pending {
                        theme::faint()
                    } else {
                        theme::red()
                    })
                    .child(conflict.name()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme::faint())
                    .child(folder),
            )
            .when(!pending, |el| {
                el.children(self.row_buttons(
                    path,
                    ("scm-conflict-button", ix),
                    &group,
                    Part::Merge,
                    Target::File(conflict.path.clone()),
                    &[
                        (Icon::FileText, "Open File", Verb::Open),
                        (Icon::Plus, "Stage, Marking It Resolved", Verb::Stage),
                    ],
                    cx,
                ))
            })
            .child(status_letter(if pending { "…" } else { "!" }, theme::red()))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(describe).build(window, cx)
            })
            .on_click(
                cx.listener(move |this, _, window, cx| {
                    this.open_file(&worktree, &file, window, cx)
                }),
            )
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_folder_row(
        &self,
        path: &Path,
        session: &Session,
        ix: usize,
        section: Section,
        folder: &Path,
        label: &str,
        depth: usize,
        expanded: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let group: SharedString = format!("scm-row-{ix}").into();
        let (worktree, toggled) = (path.to_path_buf(), folder.to_path_buf());
        let part = Part::of(section);
        let pending = session
            .scm
            .pending
            .iter()
            .any(|(p, file)| *p == part && file.starts_with(folder));
        tree_row(("scm-row", ix), depth + 1)
            .group(group.clone())
            .pr_2()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(tree_chevron(Some(expanded)))
            .child(file_icons::folder_icon(folder, expanded))
            .child(div().flex_1().min_w_0().truncate().child(label.to_string()))
            .child(self.stage_checkbox(
                path,
                ix,
                section,
                Target::Folder(folder.to_path_buf()),
                pending,
                cx,
            ))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.toggle_scm_folder(&worktree, section, toggled.clone(), cx)
            }))
            .context_menu(Self::panel_menu(
                cx.entity().downgrade(),
                path,
                part,
                Target::Folder(folder.to_path_buf()),
                false,
            ))
            .into_any_element()
    }

    fn render_local_row(
        &self,
        path: &Path,
        session: &Session,
        ix: usize,
        f: usize,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(file) = session.local.files.get(f) else {
            return tree_row(("scm-row", ix), depth + 1).into_any_element();
        };
        let section = if f < session.local.staged {
            Section::Staged
        } else {
            Section::Unstaged
        };
        let part = Part::of(section);
        let pending = session.scm.is_pending(part, &file.path);
        let submodule = session.scm.status.submodules.contains(&file.path);
        let group: SharedString = format!("scm-row-{ix}").into();
        let full_path: SharedString = match &file.old_path {
            Some(old) => format!("{} → {}", old.to_string_lossy(), file.label()).into(),
            None => file.label().into(),
        };
        let (worktree, file_path) = (path.to_path_buf(), file.path.clone());
        let staged = section == Section::Staged;
        tree_row(("scm-row", ix), depth + 1)
            .group(group.clone())
            .pr_2()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(tree_chevron(None))
            .child(file_icons::file_icon(&file.path))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if pending {
                        theme::faint()
                    } else {
                        status_color(file.status)
                    })
                    .when(file.status == FileStatus::Deleted, |el| el.line_through())
                    .child(file.name()),
            )
            .child(change_counts(file).flex_none().text_xs())
            .child(status_letter(
                if pending { "…" } else { file.status.letter() },
                status_color(file.status),
            ))
            .child(self.stage_checkbox(
                path,
                ix,
                section,
                Target::File(file.path.clone()),
                pending,
                cx,
            ))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(full_path.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_review(
                    &worktree,
                    Review::Local,
                    Some((file_path.clone(), staged)),
                    window,
                    cx,
                )
            }))
            .context_menu(Self::panel_menu(
                cx.entity().downgrade(),
                path,
                part,
                Target::File(file.path.clone()),
                submodule,
            ))
            .into_any_element()
    }

    fn render_since_row(
        &self,
        path: &Path,
        session: &Session,
        ix: usize,
        f: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(file) = session.diff.files.get(f) else {
            return tree_row(("scm-row", ix), 1).into_any_element();
        };
        let full_path: SharedString = file.label().into();
        let (worktree, file_path) = (path.to_path_buf(), file.path.clone());
        tree_row(("scm-row", ix), 1)
            .pr_2()
            .cursor_pointer()
            .hover(|s| s.bg(theme::hover()))
            .child(file_icons::file_icon(&file.path))
            .child(
                // Shrinks before the counts and letter do; the folder,
                // starting from nothing, gives way first.
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(status_color(file.status))
                    .when(file.status == FileStatus::Deleted, |el| el.line_through())
                    .child(file.name()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .text_color(theme::faint())
                    .child(file.folder()),
            )
            .child(change_counts(file).flex_none().text_xs())
            .child(status_letter(
                file.status.letter(),
                status_color(file.status),
            ))
            .tooltip(move |window, cx| {
                gpui_component::tooltip::Tooltip::new(full_path.clone()).build(window, cx)
            })
            .on_click(cx.listener(move |this, _, window, cx| {
                this.open_changes(&worktree, Some(file_path.clone()), window, cx)
            }))
            .into_any_element()
    }

    /// A row's right-click menu: the same actions as its buttons, and
    /// copying its path.
    fn panel_menu(
        workspace: WeakEntity<Workspace>,
        worktree: &Path,
        part: Part,
        target: Target,
        submodule: bool,
    ) -> impl Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu + 'static {
        let worktree = worktree.to_path_buf();
        move |menu: PopupMenu, _, _| {
            let item = |label: &'static str, icon: Icon, verb: Verb| {
                let (workspace, worktree, target) =
                    (workspace.clone(), worktree.clone(), target.clone());
                PopupMenuItem::new(label)
                    .icon(gpui_component::Icon::empty().path(icon.path()))
                    .on_click(move |_, window, cx| {
                        let _ = workspace.update(cx, |this, cx| {
                            this.act(&worktree, part, target.clone(), verb, window, cx)
                        });
                    })
            };
            let mut menu = menu;
            if let Target::File(_) = &target {
                menu = menu.item(item("Open File", Icon::FileText, Verb::Open));
            }
            menu = match part {
                Part::Staged => menu.item(item("Unstage", Icon::Minus, Verb::Unstage)),
                Part::Unstaged => {
                    let menu = menu.item(item("Stage", Icon::Plus, Verb::Stage));
                    if submodule {
                        menu
                    } else {
                        menu.item(item("Discard Changes…", Icon::Undo2, Verb::Discard).danger())
                    }
                }
                Part::Merge => menu.item(item("Stage", Icon::Plus, Verb::Stage)),
                Part::Since => menu,
            };
            if let Target::File(path) | Target::Folder(path) = &target {
                let full = worktree.join(path);
                menu = menu.item(PopupMenuItem::new("Copy Path").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(crate::paths::display(
                        &full,
                    )))
                }));
            }
            menu
        }
    }

    // ---------- Folding ----------

    fn toggle_part(&mut self, worktree: &Path, part: Part, cx: &mut Context<Self>) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        if !session.scm.folded.remove(&part) {
            session.scm.folded.insert(part);
        }
        session.rebuild_panel();
        cx.notify();
    }

    /// Opens or closes a folder in the Staged or Changes tree.
    pub(super) fn toggle_scm_folder(
        &mut self,
        worktree: &Path,
        section: Section,
        folder: PathBuf,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let collapsed = session.scm.collapsed_mut(section);
        if !collapsed.remove(&folder) {
            collapsed.insert(folder);
        }
        session.rebuild_panel();
        cx.notify();
    }

    /// Scrolls the panel to a file's row, opening what hides it: its part
    /// and, in a tree, the folders above it.
    pub(super) fn reveal_in_panel(&mut self, worktree: &Path, review: Review, file: usize) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let wanted = match review {
            Review::Local => {
                let Some(path) = session.local.files.get(file).map(|f| f.path.clone()) else {
                    return;
                };
                let section = if file < session.local.staged {
                    Section::Staged
                } else {
                    Section::Unstaged
                };
                let part = Part::of(section);
                let mut changed = session.scm.folded.remove(&part);
                let collapsed = session.scm.collapsed_mut(section);
                for folder in change_tree::ancestors(&path) {
                    changed |= collapsed.remove(folder);
                }
                if changed {
                    session.rebuild_panel();
                }
                PanelRow::File { file, depth: 0 }
            }
            Review::Since => PanelRow::Since(file),
        };
        let row = session
            .scm
            .rows
            .iter()
            .position(|row| match (row, &wanted) {
                (PanelRow::File { file: a, .. }, PanelRow::File { file: b, .. }) => a == b,
                (a, b) => a == b,
            });
        if let Some(row) = row {
            session
                .scm
                .scroll
                .scroll_to_item(row, ScrollStrategy::Nearest);
        }
    }

    // ---------- Actions ----------

    /// Does `verb` to the `target` files of `part`, asking first where it
    /// can't be undone in Git.
    pub(super) fn act(
        &mut self,
        worktree: &Path,
        part: Part,
        target: Target,
        verb: Verb,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(worktree) else {
            return;
        };
        if verb == Verb::Open {
            if let Target::File(file) = target {
                self.open_file(worktree, &file, window, cx);
            }
            return;
        }
        let local = &session.local;
        let staged = local.staged.min(local.files.len());
        let in_part: Vec<&FileDiff> = match part {
            Part::Staged => local.files[..staged].iter().collect(),
            Part::Unstaged => local.files[staged..].iter().collect(),
            Part::Merge | Part::Since => Vec::new(),
        };
        let chosen: Vec<&FileDiff> = in_part
            .into_iter()
            .filter(|f| target.covers(&f.path))
            .filter(|f| !session.scm.is_pending(part, &f.path))
            .collect();
        match (part, verb) {
            (Part::Merge, Verb::Stage) => {
                let paths: Vec<PathBuf> = session
                    .scm
                    .status
                    .conflicts
                    .iter()
                    .map(|c| c.path.clone())
                    .filter(|p| target.covers(p))
                    .collect();
                self.stage_conflicts(worktree, paths, window, cx);
            }
            (Part::Unstaged, Verb::Stage) => {
                let paths: Vec<PathBuf> = chosen.iter().map(|f| f.path.clone()).collect();
                let pending = paths.iter().map(|p| (part, p.clone())).collect();
                self.queue_action(worktree, Action::Stage(paths), pending, cx);
            }
            (Part::Staged, Verb::Unstage) => {
                let paths: Vec<PathBuf> =
                    chosen.iter().flat_map(|f| scm::unstage_names(f)).collect();
                let pending = chosen.iter().map(|f| (part, f.path.clone())).collect();
                self.queue_action(worktree, Action::Unstage(paths), pending, cx);
            }
            (Part::Unstaged, Verb::Discard) => {
                let submodules = &session.scm.status.submodules;
                let discards: Vec<Discard> = chosen
                    .iter()
                    .filter(|f| !submodules.contains(&f.path))
                    .map(|f| Discard::of(f))
                    .collect();
                self.confirm_discard(worktree, discards, window, cx);
            }
            _ => {}
        }
    }

    /// Stages conflicted files, asking first if any still has conflict
    /// markers: staging is how Git is told a conflict is resolved.
    fn stage_conflicts(
        &mut self,
        worktree: &Path,
        paths: Vec<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if paths.is_empty() {
            return;
        }
        let worktree = worktree.to_path_buf();
        cx.spawn_in(window, async move |this, cx| {
            let (root, task_paths) = (worktree.clone(), paths.clone());
            let marked: Vec<PathBuf> = cx
                .background_spawn(async move {
                    task_paths
                        .into_iter()
                        .filter(|p| scm::has_conflict_markers(&root, p))
                        .collect()
                })
                .await;
            let go_ahead = if marked.is_empty() {
                true
            } else {
                let title = match &marked[..] {
                    [one] => format!(
                        "{} still has conflict markers. Stage it anyway?",
                        one.file_name().unwrap_or(one.as_os_str()).to_string_lossy()
                    ),
                    many => format!(
                        "{} files still have conflict markers. Stage them anyway?",
                        many.len()
                    ),
                };
                let answer = this.update_in(cx, |_, window, cx| {
                    window.prompt(
                        PromptLevel::Warning,
                        &title,
                        Some(
                            "Lines like <<<<<<< and >>>>>>> are still in them. Staging marks the \
                             conflict resolved with those lines in the file.",
                        ),
                        &["Stage Anyway", "Cancel"],
                        cx,
                    )
                });
                match answer {
                    Ok(answer) => answer.await == Ok(0),
                    Err(_) => false,
                }
            };
            if go_ahead {
                let _ = this.update(cx, |this, cx| {
                    let pending = paths.iter().map(|p| (Part::Merge, p.clone())).collect();
                    this.queue_action(&worktree, Action::Stage(paths), pending, cx);
                });
            }
        })
        .detach();
    }

    /// Asks before discarding, then discards.
    fn confirm_discard(
        &mut self,
        worktree: &Path,
        discards: Vec<Discard>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if discards.is_empty() {
            return;
        }
        let trash = file_ops::TRASH;
        let name = |path: &Path| {
            path.file_name()
                .unwrap_or(path.as_os_str())
                .to_string_lossy()
                .into_owned()
        };
        let (title, detail, confirm) = match &discards[..] {
            [Discard::Restore(path)] => (
                format!("Discard changes to {}?", name(path)),
                format!(
                    "Its changes on disk are thrown away; what's staged stays. A copy goes to \
                     the {trash} first, so you can get it back."
                ),
                "Discard Changes".to_string(),
            ),
            [Discard::Trash(path) | Discard::TrashIntended(path)] => (
                format!("Move {} to the {trash}?", name(path)),
                format!(
                    "It's new, so discarding it deletes it. You can put it back from the {trash}."
                ),
                format!("Move to {trash}"),
            ),
            many => (
                format!("Discard changes to {} files?", many.len()),
                format!(
                    "Changes on disk are thrown away and new files are deleted; what's staged \
                     stays. Copies go to the {trash} first, so you can get them back."
                ),
                format!("Discard {} Files", many.len()),
            ),
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &[confirm.as_str(), "Cancel"],
            cx,
        );
        let worktree = worktree.to_path_buf();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                let pending = discards
                    .iter()
                    .map(|d| (Part::Unstaged, d.path().to_path_buf()))
                    .collect();
                this.queue_action(&worktree, Action::Discard(discards), pending, cx);
            });
        })
        .detach();
    }

    /// Stages, unstages or discards hunk `h` of file `f` in the Changes tab:
    /// the lines picked in it, or all of it. Discarding asks first.
    pub(super) fn act_on_hunk(
        &mut self,
        worktree: &Path,
        f: usize,
        h: usize,
        action: HunkAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get(worktree) else {
            return;
        };
        let Some(file) = session.local.files.get(f) else {
            return;
        };
        let Some(hunk) = file.hunks.get(h) else {
            return;
        };
        let part = match section_of(&session.local, f) {
            Section::Staged => Part::Staged,
            Section::Unstaged => Part::Unstaged,
        };
        if session.scm.is_pending(part, &file.path) {
            return;
        }
        let picked = session
            .scm
            .picked_in(&session.local, f, h)
            .map(|p| p.lines.clone())
            .filter(|lines| !lines.is_empty());
        let lines = picked.as_ref().map(BTreeSet::len);
        let action = Action::Hunk {
            file: scm::HunkFile::of(file),
            action,
            hunk: hunk.clone(),
            ix: h,
            picked,
        };
        // Both parts change: what leaves one arrives in the other.
        let pending = vec![
            (Part::Staged, file.path.clone()),
            (Part::Unstaged, file.path.clone()),
        ];
        let Action::Hunk {
            action: HunkAction::Discard,
            ..
        } = &action
        else {
            if let Some(session) = self.sessions.get_mut(worktree) {
                session.scm.picked = None;
            }
            self.queue_action(worktree, action, pending, cx);
            return;
        };
        let name = file
            .path
            .file_name()
            .unwrap_or(file.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let (title, confirm) = match lines {
            Some(n) => (
                format!("Discard {} in {name}?", plural(n, "line")),
                format!("Discard {}", plural(n, "Line")),
            ),
            None => (
                format!("Discard this hunk of {name}?"),
                "Discard Hunk".to_string(),
            ),
        };
        let detail = format!(
            "The file on disk goes back to what's staged there. A copy of it goes to the {} \
             first, so you can get it back.",
            file_ops::TRASH
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &title,
            Some(&detail),
            &[confirm.as_str(), "Cancel"],
            cx,
        );
        let worktree = worktree.to_path_buf();
        cx.spawn(async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            let _ = this.update(cx, |this, cx| {
                if let Some(session) = this.sessions.get_mut(&worktree) {
                    session.scm.picked = None;
                }
                this.queue_action(&worktree, action, pending, cx);
            });
        })
        .detach();
    }

    /// Picks or unpicks changed line `l` of hunk `h` of file `f` in the
    /// Changes tab; with Shift, every changed line from the last one picked
    /// to it. Lines are picked in one hunk at a time.
    pub(super) fn pick_line(
        &mut self,
        worktree: &Path,
        f: usize,
        h: usize,
        l: usize,
        range: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let local = &session.local;
        let Some(file) = local.files.get(f) else {
            return;
        };
        let Some(hunk) = file.hunks.get(h) else {
            return;
        };
        let changed = |ix: usize| {
            hunk.lines
                .get(ix)
                .is_some_and(|line| matches!(line.kind, LineKind::Added | LineKind::Removed))
        };
        if !changed(l) || !scm::hunks_allowed(file) {
            return;
        }
        let here = session.scm.picked_in(local, f, h).is_some();
        if !here {
            session.scm.picked = Some(Picked {
                path: file.path.clone(),
                section: section_of(local, f),
                hunk: h,
                digest: hunk.digest,
                lines: BTreeSet::new(),
                anchor: l,
            });
        }
        let Some(picked) = session.scm.picked.as_mut() else {
            return;
        };
        if range && here {
            let (from, to) = (picked.anchor.min(l), picked.anchor.max(l));
            picked.lines.extend((from..=to).filter(|&ix| changed(ix)));
        } else {
            if !picked.lines.remove(&l) {
                picked.lines.insert(l);
            }
            picked.anchor = l;
        }
        if picked.lines.is_empty() {
            session.scm.picked = None;
        }
        cx.notify();
    }

    /// Lets go of the lines picked in the Changes tab.
    pub(super) fn clear_picked(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        if let Some(session) = self.sessions.get_mut(worktree)
            && session.scm.picked.take().is_some()
        {
            cx.notify();
        }
    }

    /// Queues an action on the worktree's files, and starts it if nothing
    /// else is running there.
    pub(super) fn queue_action(
        &mut self,
        worktree: &Path,
        action: Action,
        pending: Vec<(Part, PathBuf)>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.sessions.get_mut(worktree) else {
            return;
        };
        let empty = match &action {
            Action::Stage(paths) | Action::Unstage(paths) => paths.is_empty(),
            Action::Discard(files) => files.is_empty(),
            Action::Commit(message) => message.trim().is_empty(),
            Action::Hunk { .. } => false,
        };
        if empty {
            return;
        }
        session.scm.pending.extend(pending);
        session.scm.queue.push_back(action);
        self.run_next_action(worktree, cx);
        cx.notify();
    }

    fn run_next_action(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        let Some(scm) = self.sessions.get_mut(worktree).map(|s| &mut s.scm) else {
            return;
        };
        if scm.running {
            return;
        }
        let Some(action) = scm.queue.pop_front() else {
            return;
        };
        scm.running = true;
        let born = scm.status.born;
        let worktree = worktree.to_path_buf();
        let commit = match &action {
            Action::Commit(message) => Some(message.clone()),
            _ => None,
        };
        cx.spawn(async move |this, cx| {
            let root = worktree.clone();
            let result = cx
                .background_spawn(async move { run_action(&root, action, born) })
                .await;
            let _ = this.update(cx, |this, cx| {
                if let Some(scm) = this.sessions.get_mut(&worktree).map(|s| &mut s.scm) {
                    scm.running = false;
                    scm.actions_done += 1;
                }
                if let Some(message) = commit {
                    this.commit_done(&worktree, message, result);
                } else if let Err(error) = result {
                    if error.downcast_ref::<scm::ChangedSinceShown>().is_some() {
                        this.notice = Some(Notice {
                            text: error.to_string().into(),
                            is_error: false,
                            command: None,
                        });
                    } else {
                        this.show_error(format!("{error:#}"));
                    }
                }
                let more = this
                    .sessions
                    .get(&worktree)
                    .is_some_and(|s| !s.scm.queue.is_empty());
                if more {
                    this.run_next_action(&worktree, cx);
                } else {
                    this.load_diff(&worktree, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the Changes tab or the review since the base, scrolled to a
    /// file if one is given: by path and, in the Changes tab, whether it's
    /// the staged one.
    pub(super) fn open_review(
        &mut self,
        worktree: &Path,
        review: Review,
        file: Option<(PathBuf, bool)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let current = self.diff_on_screen(worktree);
        let session = self
            .sessions
            .entry(worktree.to_path_buf())
            .or_insert_with(Session::new);
        let item = match review {
            Review::Local => Item::Local,
            Review::Since => Item::Since,
        };
        if file.is_some() {
            session.review_mut(review).reveal = file;
        }
        let ix = match session.items.iter().position(|i| i.is(&item)) {
            Some(ix) => {
                session.active = ix;
                ix
            }
            None => session.insert(item),
        };
        session.tab_scroll.scroll_to_item(ix);
        let loaded = session.review(review).loaded;
        window.focus(&self.focus_handle, cx);
        if current && loaded {
            self.reveal_in_diff(worktree, review);
        } else {
            self.load_diff(worktree, cx);
        }
        cx.notify();
    }
}

/// What a button or menu item does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Verb {
    Open,
    Stage,
    Unstage,
    Discard,
}

/// Runs an action, in the background.
fn run_action(worktree: &Path, action: Action, born: bool) -> anyhow::Result<()> {
    match action {
        Action::Stage(paths) => scm::stage(worktree, &paths),
        Action::Unstage(paths) => scm::unstage(worktree, &paths, born),
        Action::Discard(files) => scm::discard(worktree, &files),
        Action::Commit(message) => git::commit(worktree, &message),
        Action::Hunk {
            file,
            action,
            hunk,
            ix,
            picked,
        } => scm::apply_hunk(worktree, &file, action, born, &hunk, ix, picked.as_ref()),
    }
}

/// `+12 −3`, green and red, or a new file's size when it wasn't read.
pub(super) fn change_counts(file: &FileDiff) -> gpui::Div {
    match file.unread {
        Some(unread) => div()
            .text_color(theme::faint())
            .child(file_size(unread.bytes())),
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
    }
}

fn status_letter(letter: &'static str, color: Hsla) -> gpui::Div {
    div()
        .w_6()
        .flex_none()
        .flex()
        .justify_end()
        .text_xs()
        .text_color(color)
        .child(letter)
}
