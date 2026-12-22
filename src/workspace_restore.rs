//! Bringing each worktree's terminals back after Heatblast restarts.
//!
//! - **Saving.** Every [`SAVE_EVERY`], in the background, for the worktrees
//!   whose terminals changed; and at quit, at once, before the terminals
//!   stop. So after a crash what comes back is at most that old.
//! - **Restoring.** The files are read in the background at startup. The
//!   first time a worktree is selected, its shells start again in their
//!   saved folders, in order, with the same tab shown and their last lines
//!   above the new prompt. Nothing is run.
//! - **Whose file it is.** A copy of Heatblast writes a worktree's file only
//!   once it has restored it or opened a terminal there, so a worktree not
//!   visited this time keeps its file as it was. With two copies running,
//!   the last to save wins.
//! - **Cleaning up.** Closing every terminal removes the file, as does
//!   deleting the worktree or its project in the app. A new worktree at an
//!   old path starts clean. Otherwise a file goes only once its project has
//!   loaded and the worktree's folder is really gone.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use gpui::{AppContext as _, Context, Window};

use super::{Item, Session, Workspace};
use crate::saved_terminals::{self, SavedTerminal, SavedWorktree};
use crate::terminal;

/// How often changed terminals are saved while Heatblast runs.
pub(super) const SAVE_EVERY: Duration = Duration::from_secs(30);

/// What this copy last wrote for a worktree it owns.
#[derive(Clone, Debug)]
enum Written {
    /// Not known: the file may hold anything, so the next save writes it.
    Unknown,
    /// No file.
    Nothing,
    /// Shares the immutable scrollback buffers with the views.
    Content(SavedWorktree),
}

pub(super) struct Saves {
    folder: PathBuf,
    /// Where each terminal's shell history goes.
    pub(super) history_folder: PathBuf,
    /// What was saved, by worktree, until it's restored. `None` until the
    /// files have been read.
    loaded: Option<HashMap<PathBuf, SavedWorktree>>,
    /// The worktrees whose files this copy writes, and what it last wrote.
    owned: HashMap<PathBuf, Written>,
    /// The newest save written for each file, so a slow background save
    /// can't put back what a newer one replaced, at quit included.
    newest: Arc<Mutex<WriteHistory>>,
    next_save: u64,
    restoring: HashMap<PathBuf, u64>,
    pending: HashMap<PathBuf, u64>,
    /// Files being deleted in the background, by the save that deletes
    /// them: quitting deletes them at once, in case that hasn't run yet.
    forgetting: HashMap<PathBuf, u64>,
    /// Keep pending and failed tabs in their original slots until restored.
    preserved_tabs: HashMap<PathBuf, Vec<(usize, SavedTerminal)>>,
    restore_errors: HashMap<PathBuf, (i64, String)>,
    /// The last save failure said for each worktree, so one that repeats
    /// every save is said once, until a save there works again.
    reported: HashMap<PathBuf, String>,
}

impl Saves {
    pub(super) fn new(config_path: &Path) -> Self {
        Self {
            folder: saved_terminals::folder(config_path),
            history_folder: terminal::shell_history::folder(config_path),
            loaded: None,
            owned: HashMap::new(),
            newest: Arc::default(),
            next_save: 1,
            restoring: HashMap::new(),
            pending: HashMap::new(),
            forgetting: HashMap::new(),
            preserved_tabs: HashMap::new(),
            restore_errors: HashMap::new(),
            reported: HashMap::new(),
        }
    }

    /// From now on this copy saves `worktree`'s terminals.
    pub(super) fn own(&mut self, worktree: &Path) {
        // A new worktree at a forgotten one's path: its own saves, numbered
        // later, win over the deletion, which quitting mustn't repeat.
        self.forgetting.remove(worktree);
        self.owned
            .entry(worktree.to_path_buf())
            .or_insert(Written::Unknown);
    }

    /// Takes in what a write did: a worktree that failed is written again
    /// at the next save. Returns what to say: each damaged save kept aside,
    /// and each failure not already said for its worktree.
    fn take_report(&mut self, report: Report) -> Vec<String> {
        for path in &report.saved {
            self.reported.remove(path);
        }
        let mut said = report.kept;
        for (path, message) in report.failed {
            if let Some(written) = self.owned.get_mut(&path) {
                *written = Written::Unknown;
            }
            if self.reported.get(&path) != Some(&message) {
                said.push(message.clone());
                self.reported.insert(path, message);
            }
        }
        said
    }

    #[cfg(test)]
    pub(super) fn folder(&self) -> &Path {
        &self.folder
    }

    /// What every write of a terminal file locks, for a test to hold as a
    /// slow background save does.
    #[cfg(test)]
    pub(super) fn write_lock(&self) -> Arc<Mutex<WriteHistory>> {
        self.newest.clone()
    }

    #[cfg(test)]
    pub(super) fn is_loaded(&self) -> bool {
        self.loaded.is_some()
    }
}

/// One file to write, or to remove when there's nothing to save.
type Write = (PathBuf, Option<SavedWorktree>);

type WriteHistory = HashMap<PathBuf, (u64, Option<saved_terminals::Stamp>)>;

#[derive(Default)]
struct Report {
    /// Worktrees whose file was written or removed.
    saved: Vec<PathBuf>,
    /// Worktrees whose file couldn't be, with why.
    failed: Vec<(PathBuf, String)>,
    /// Where damaged saves were kept before being replaced.
    kept: Vec<String>,
}

/// Writes `writes`, saved as number `save`, skipping any file a newer save
/// has written already.
fn write_all(folder: &Path, newest: &Mutex<WriteHistory>, save: u64, writes: Vec<Write>) -> Report {
    let mut report = Report::default();
    for (path, worktree) in writes {
        // Held for one file at a time, not the batch: each file is synced
        // to disk, and the save at quit, on the UI thread, shouldn't wait
        // for a whole batch of them.
        let mut newest = newest.lock().unwrap_or_else(|e| e.into_inner());
        let (sequence, known) = newest.entry(path.clone()).or_default();
        if *sequence > save {
            continue;
        }
        *sequence = save;
        let result =
            saved_terminals::check_replace(folder, &path, known.as_ref()).and_then(|backup| {
                if let Some(backup) = backup {
                    report.kept.push(format!(
                        "Kept a damaged terminal save at {}.",
                        crate::paths::display(&backup)
                    ));
                }
                match &worktree {
                    Some(worktree) => saved_terminals::save(folder, worktree),
                    None => saved_terminals::remove(folder, &path).map(|()| None),
                }
            });
        match result {
            Ok(stamp) => {
                *known = stamp;
                report.saved.push(path);
            }
            Err(error) => {
                let message = format!(
                    "Couldn't save terminals for {}. {error:#}",
                    crate::paths::display(&path)
                );
                report.failed.push((path, message));
            }
        }
    }
    report
}

/// The capture timestamp is irrelevant. Unchanged snapshots share their
/// allocation, so the periodic check never traverses scrollback bytes.
fn unchanged(a: &SavedWorktree, b: &SavedWorktree) -> bool {
    a.project == b.project
        && a.shown == b.shown
        && a.terminals.len() == b.terminals.len()
        && a.terminals.iter().zip(&b.terminals).all(|(a, b)| {
            a.number == b.number
                && a.cwd == b.cwd
                && a.running == b.running
                && a.history == b.history
                && Arc::ptr_eq(&a.lines, &b.lines)
        })
}

fn start_saved(
    worktree: &Path,
    terminal: &SavedTerminal,
    when: &str,
    history_folder: &Path,
) -> anyhow::Result<terminal::Spawned> {
    let mut note = format!("Restored · {when}");
    let cwd = match &terminal.cwd {
        Some(cwd) if cwd.is_dir() => cwd.as_path(),
        Some(cwd) => {
            note.push_str(&format!(
                " · {} is gone, so this starts in the worktree's folder",
                crate::paths::display(cwd)
            ));
            worktree
        }
        None => worktree,
    };
    if let Some(running) = &terminal.running {
        note.push_str(&format!(" · {} was running", running.label()));
    }
    // A save from before terminals had their own history starts a new one.
    let history = terminal::ShellHistory::open(history_folder, terminal.history.as_deref());
    terminal::spawn_restored(cwd, &terminal.lines, &note, Some(history))
}

/// Shells started for a worktree deleted during restore must be hung up.
pub(super) struct PendingShell(pub(super) Option<terminal::Spawned>);
impl Drop for PendingShell {
    fn drop(&mut self) {
        if let Some(shell) = self.0.take() {
            shell.stop();
        }
    }
}

/// When a terminal was saved, as the line above its new prompt shows it:
/// "19 Dec 23:41".
fn saved_when(seconds: i64) -> String {
    jiff::Timestamp::from_second(seconds)
        .map(|time| {
            time.to_zoned(jiff::tz::TimeZone::system())
                .strftime("%-d %b %H:%M")
                .to_string()
        })
        .unwrap_or_default()
}

impl Workspace {
    /// Deletes the shell histories of terminals that are neither open nor
    /// saved (see `terminal::shell_history::prune`).
    fn prune_shell_histories(&self, cx: &mut Context<Self>) {
        let mut keep = HashSet::new();
        let saved = self.saves.loaded.iter().flat_map(|loaded| loaded.values());
        for tab in saved.flat_map(|worktree| &worktree.terminals).chain(
            self.saves
                .preserved_tabs
                .values()
                .flatten()
                .map(|(_, tab)| tab),
        ) {
            keep.extend(tab.history.clone());
        }
        for session in self.sessions.values() {
            for item in &session.items {
                if let Item::Terminal { view, .. } = item {
                    keep.extend(view.read(cx).history_id().map(String::from));
                }
            }
        }
        let folder = self.saves.history_folder.clone();
        cx.background_spawn(async move {
            terminal::shell_history::prune(&folder, &keep, terminal::shell_history::UNUSED_KEPT);
        })
        .detach();
    }

    /// Reads the saved terminals in the background, then restores the
    /// worktree shown if it was selected meanwhile.
    pub(super) fn load_saved_terminals(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let folder = self.saves.folder.clone();
        let history = self.saves.newest.clone();
        cx.spawn_in(window, async move |this, cx| {
            let (loaded, warnings) = cx
                .background_spawn(async move {
                    saved_terminals::load_with_stamps(&folder, |path, stamp| {
                        history
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .entry(path.to_owned())
                            .or_insert((0, Some(stamp)));
                    })
                })
                .await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saves.loaded = Some(loaded);
                if let Some(first) = warnings.first() {
                    for message in &warnings {
                        log::warn!("{message}");
                    }
                    if this.notice.is_none() {
                        this.notice = Some(super::Notice {
                            text: first.clone().into(),
                            is_error: true,
                            command: None,
                        });
                    }
                }
                let roots: Vec<PathBuf> = this
                    .projects
                    .iter()
                    .filter(|p| p.loaded && p.error.is_none())
                    .map(|p| p.root.clone())
                    .collect();
                for root in roots {
                    this.prune_saved_terminals(&root, cx);
                }
                // A save that couldn't be read may name histories too: none
                // is deleted until every save reads.
                if warnings.is_empty() {
                    this.prune_shell_histories(cx);
                }
                // Worktrees that opened a terminal before the files were
                // read get theirs back too, ahead of the new one.
                let waiting: Vec<PathBuf> = this
                    .saves
                    .owned
                    .keys()
                    .filter(|path| this.sessions.get(*path).is_some_and(|s| !s.restore_checked))
                    .cloned()
                    .collect();
                for path in waiting {
                    this.restore_terminals(&path, window, cx);
                }
                if let Some(path) = this.selected.clone() {
                    this.restore_terminals(&path, window, cx);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Brings back `worktree`'s saved terminals, the first time it's asked
    /// for once the files are read. Their tabs go first, in their saved
    /// order. With no other tabs open, the one shown when saved is shown.
    pub(super) fn restore_terminals(
        &mut self,
        worktree: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.saves.loaded.is_none() {
            return;
        }
        let session = self
            .sessions
            .entry(worktree.to_path_buf())
            .or_insert_with(Session::new);
        if session.restore_checked {
            return;
        }
        session.restore_checked = true;
        let Some(saved) = self
            .saves
            .loaded
            .as_mut()
            .and_then(|loaded| loaded.remove(worktree))
        else {
            return;
        };

        for tab in &saved.terminals {
            session.terminals_opened = session.terminals_opened.max(tab.number);
        }
        self.saves.own(worktree);
        self.start_restore(
            worktree.to_path_buf(),
            saved.terminals.into_iter().enumerate().collect(),
            saved.saved_at,
            saved.shown,
            window,
            cx,
        );
    }

    pub(super) fn failed_restores(&self, path: &Path) -> usize {
        if self.saves.restoring.contains_key(path) {
            return 0;
        }
        self.saves.preserved_tabs.get(path).map_or(0, Vec::len)
    }

    pub(super) fn manage_failed_restores(
        &mut self,
        path: &Path,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.failed_restores(path) == 0 {
            return;
        }
        let path = path.to_path_buf();
        let tabs = self.saves.preserved_tabs[&path].clone();
        let names = tabs
            .iter()
            .map(|(_, t)| format!("Terminal {}", t.number))
            .collect::<Vec<_>>()
            .join(", ");
        let answer = window.prompt(
            gpui::PromptLevel::Warning,
            "Some terminals couldn't start",
            Some(&format!("{names}. Retry opening these tabs or forget their saved history permanently. Open tabs stay unchanged.")),
            &["Retry", "Forget Saved Tabs", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(choice) = answer.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                if this.failed_restores(&path) == 0
                    || this.saves.preserved_tabs.get(&path) != Some(&tabs)
                {
                    return;
                }
                if choice > 1 {
                    return;
                }
                let Some((saved_at, message)) = this.saves.restore_errors.remove(&path) else {
                    return;
                };
                if this
                    .notice
                    .as_ref()
                    .is_some_and(|n| n.text.as_ref() == message)
                {
                    this.notice = None;
                }
                match choice {
                    0 => this.start_restore(path, tabs, saved_at, None, window, cx),
                    1 => {
                        this.saves.preserved_tabs.remove(&path);
                        this.save_terminals(false, cx);
                    }
                    _ => return,
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn start_restore(
        &mut self,
        path: PathBuf,
        tabs: Vec<(usize, SavedTerminal)>,
        saved_at: i64,
        active: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let ticket = self.saves.next_save;
        self.saves.next_save += 1;
        self.saves.restoring.insert(path.clone(), ticket);
        // Until the restored views are attached, a quit must preserve
        // both the original tabs and any newly opened meanwhile.
        self.saves.preserved_tabs.insert(path.clone(), tabs.clone());
        let history_folder = self.saves.history_folder.clone();
        cx.spawn_in(window, async move |this, cx| {
            let when = saved_when(saved_at);
            let mut restored = Vec::new();
            let mut failed = Vec::new();
            let mut shown = None;
            for (ix, tab) in tabs {
                let (root, when) = (path.clone(), when.clone());
                let history_folder = history_folder.clone();
                let (tab, result) = cx
                    .background_spawn(async move {
                        let result = start_saved(&root, &tab, &when, &history_folder)
                            .map(|shell| PendingShell(Some(shell)));
                        (tab, result)
                    })
                    .await;
                let attached = this.update_in(cx, |this, window, cx| {
                    if this.saves.restoring.get(&path) != Some(&ticket)
                        || !this.sessions.contains_key(&path)
                    {
                        return false;
                    }
                    match result {
                        Ok(mut shell) => {
                            let view =
                                this.terminal_view(shell.0.take().expect("new shell"), window, cx);
                            view.update(cx, |view, _| {
                                view.seed_history(tab.lines);
                                if let Some(running) = tab.running {
                                    view.type_back(running);
                                }
                            });
                            if active == Some(ix) {
                                shown = Some(restored.len());
                            }
                            restored.push((
                                ix.saturating_sub(failed.len()),
                                Item::Terminal {
                                    view,
                                    number: tab.number,
                                },
                            ));
                        }
                        Err(error) => {
                            failed.push((ix, tab));
                            let message = format!(
                                "Couldn't restore a terminal. Its saved history is kept. {error:#}"
                            );
                            this.saves
                                .restore_errors
                                .insert(path.clone(), (saved_at, message.clone()));
                            this.show_error(message);
                        }
                    }
                    true
                });
                if !matches!(attached, Ok(true)) {
                    return;
                }
            }
            let _ = this.update_in(cx, |this, window, cx| {
                if this.saves.restoring.get(&path) != Some(&ticket) {
                    return;
                }
                this.saves.restoring.remove(&path);
                this.saves.preserved_tabs.remove(&path);
                if !failed.is_empty() {
                    this.saves.preserved_tabs.insert(path.clone(), failed);
                }
                let Some(session) = this.sessions.get_mut(&path) else {
                    return;
                };
                let had_tabs = !session.items.is_empty();
                for (slot, item) in restored {
                    let slot = slot.min(session.items.len());
                    if had_tabs && slot <= session.active {
                        session.active += 1;
                    }
                    session.items.insert(slot, item);
                }
                if !had_tabs {
                    session.active = shown.unwrap_or(0);
                }
                session.tab_scroll.scroll_to_item(session.active);
                if !had_tabs
                    && this.selected.as_ref() == Some(&path)
                    && this.modal.is_none()
                    && this.focus_handle.is_focused(window)
                    && let Some(focus) = session.active_item().and_then(|i| i.focus_handle(cx))
                {
                    window.focus(&focus, cx);
                }
                // Saved now, not at the next tick, so a terminal that got a
                // new history id (see `ShellHistory::open`) keeps it after a
                // crash.
                this.save_terminals(false, cx);
                cx.notify();
            });
        })
        .detach();
    }

    /// Copies the last lines of every terminal that printed something since
    /// last time, so the copy kept from before a full-screen program opened
    /// is at most a second old.
    pub(super) fn copy_terminal_lines(&mut self, cx: &mut Context<Self>) {
        let views: Vec<_> = self
            .sessions
            .values()
            .flat_map(|session| session.terminals().cloned())
            .collect();
        for view in views {
            view.update(cx, |view, cx| view.copy_lines(cx));
        }
    }

    /// What to save for `worktree`: `None` when it has no terminals, or
    /// isn't open at all any more.
    fn terminals_to_save(
        &self,
        worktree: &Path,
        flush: bool,
        cx: &mut Context<Self>,
    ) -> Option<SavedWorktree> {
        let session = self.sessions.get(worktree)?;
        let mut shown = None;
        let mut views = Vec::new();
        for (ix, item) in session.items.iter().enumerate() {
            if let Item::Terminal { view, number } = item {
                if ix == session.active {
                    shown = Some(views.len());
                }
                views.push((view.clone(), *number));
            }
        }
        let failed = self
            .saves
            .preserved_tabs
            .get(worktree)
            .map(Vec::as_slice)
            .unwrap_or_default();
        let mut terminals = views
            .into_iter()
            .take(saved_terminals::MAX_TERMINALS.saturating_sub(failed.len()))
            .map(|(view, number)| {
                view.update(cx, |view, cx| SavedTerminal {
                    number,
                    cwd: view.current_dir(),
                    lines: view.saved_lines(flush),
                    running: view.running_to_save(cx),
                    history: view.history_id().map(String::from),
                })
            })
            .collect::<Vec<_>>();
        for (ix, tab) in failed {
            let slot = (*ix).min(terminals.len());
            if let Some(active) = &mut shown
                && *active >= slot
            {
                *active += 1;
            }
            terminals.insert(slot, tab.clone());
        }
        if terminals.is_empty() {
            return None;
        }
        Some(SavedWorktree {
            version: saved_terminals::VERSION,
            path: worktree.to_path_buf(),
            project: self.project_of(worktree).unwrap_or(worktree).to_path_buf(),
            saved_at: jiff::Timestamp::now().as_second(),
            shown: shown.filter(|&shown| shown < terminals.len()),
            terminals,
        })
    }

    /// Saves the terminals of every worktree this copy owns whose terminals
    /// changed since it last saved them. `now` writes before returning, as
    /// at quit; otherwise it's written in the background.
    pub(super) fn save_terminals(&mut self, now: bool, cx: &mut Context<Self>) {
        // Until the files are read, saving could replace one not yet
        // restored.
        if self.saves.loaded.is_none() {
            return;
        }
        let mut writes = Vec::new();
        let owned: Vec<PathBuf> = self.saves.owned.keys().cloned().collect();
        for path in owned {
            if !now && self.saves.restoring.contains_key(&path) {
                continue;
            }
            // A worktree where every shell failed should keep the
            // original file byte for byte, including its active tab.
            if self.saves.preserved_tabs.contains_key(&path)
                && matches!(self.saves.owned.get(&path), Some(Written::Unknown))
                && self
                    .sessions
                    .get(&path)
                    .is_some_and(|s| s.terminals().next().is_none())
            {
                continue;
            }
            let worktree = self.terminals_to_save(&path, now, cx);
            let open = self.sessions.contains_key(&path);
            let same = match (self.saves.owned.get(&path), &worktree) {
                (Some(Written::Nothing), None) => true,
                (Some(Written::Content(previous)), Some(next)) => unchanged(previous, next),
                _ => false,
            };
            // A queued write might not even have started when quit runs.
            let same = same && !(now && self.saves.pending.contains_key(&path));
            if same && open {
                continue;
            }
            let written = worktree
                .as_ref()
                .map_or(Written::Nothing, |w| Written::Content(w.clone()));
            if !same {
                writes.push((path.clone(), worktree));
            }
            if open {
                self.saves.owned.insert(path, written);
            } else {
                // Closed for good, as when Git no longer has it: there's
                // nothing more to save for it.
                self.saves.owned.remove(&path);
            }
        }
        if now {
            // Deletions not yet done in the background are done now.
            for path in std::mem::take(&mut self.saves.forgetting).into_keys() {
                if !writes.iter().any(|(written, _)| *written == path) {
                    writes.push((path, None));
                }
            }
        }
        if writes.is_empty() {
            return;
        }
        let save = self.saves.next_save;
        self.saves.next_save += 1;
        for (path, _) in &writes {
            if now {
                self.saves.pending.remove(path);
            } else {
                self.saves.pending.insert(path.clone(), save);
            }
        }
        if now {
            let report = write_all(&self.saves.folder, &self.saves.newest, save, writes);
            if self.save_report(report) {
                cx.notify();
            }
            return;
        }
        self.write_in_background(save, writes, |saves| &mut saves.pending, cx);
    }

    /// Writes `writes` as save number `save` in the background, then says
    /// what failed, unless a later write of the same file has been asked
    /// for since. `in_flight` is the map that numbers the writes asked for.
    fn write_in_background(
        &mut self,
        save: u64,
        writes: Vec<Write>,
        in_flight: fn(&mut Saves) -> &mut HashMap<PathBuf, u64>,
        cx: &mut Context<Self>,
    ) {
        let folder = self.saves.folder.clone();
        let newest = self.saves.newest.clone();
        cx.spawn(async move |this, cx| {
            let mut report = cx
                .background_spawn(async move { write_all(&folder, &newest, save, writes) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let in_flight = in_flight(&mut this.saves);
                report
                    .failed
                    .retain(|(path, _)| in_flight.get(path) == Some(&save));
                in_flight.retain(|_, n| *n != save);
                if this.save_report(report) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Says what a write needs saying. Returns whether it said anything.
    fn save_report(&mut self, report: Report) -> bool {
        let said = self.saves.take_report(report);
        if said.is_empty() {
            return false;
        }
        self.show_error(said.join(" "));
        true
    }

    /// Deletes `worktree`'s saved terminals: it was deleted in the app, or
    /// a new worktree is taking its path. This copy forgets them at once;
    /// the file goes in the background, numbered like any save, so a later
    /// save of the same path still wins and nothing waits on a save in
    /// progress.
    pub(super) fn forget_saved_terminals(&mut self, worktree: &Path, cx: &mut Context<Self>) {
        if let Some(loaded) = &mut self.saves.loaded {
            loaded.remove(worktree);
        }
        self.saves.owned.remove(worktree);
        self.saves.restoring.remove(worktree);
        self.saves.preserved_tabs.remove(worktree);
        self.saves.restore_errors.remove(worktree);
        self.saves.pending.remove(worktree);
        self.saves.reported.remove(worktree);
        let save = self.saves.next_save;
        self.saves.next_save += 1;
        self.saves.forgetting.insert(worktree.to_path_buf(), save);
        let writes = vec![(worktree.to_path_buf(), None)];
        self.write_in_background(save, writes, |saves| &mut saves.forgetting, cx);
    }

    /// Deletes the saved terminals of a project being removed from the app,
    /// including those of worktrees no longer listed.
    pub(super) fn forget_saved_project(
        &mut self,
        root: &Path,
        worktrees: &[PathBuf],
        cx: &mut Context<Self>,
    ) {
        let mut paths = worktrees.to_vec();
        if let Some(loaded) = &self.saves.loaded {
            paths.extend(
                loaded
                    .values()
                    .filter(|saved| saved.project == root)
                    .map(|saved| saved.path.clone()),
            );
        }
        for path in paths {
            self.forget_saved_terminals(&path, cx);
        }
    }

    /// Once `root`'s project has loaded, deletes the saved terminals of its
    /// worktrees Git doesn't list whose folders are really gone. Which are
    /// is asked of the disk in the background: a project reloads after
    /// every commit.
    pub(super) fn prune_saved_terminals(&mut self, root: &Path, cx: &mut Context<Self>) {
        let unlisted = self.unlisted_saves(root);
        if unlisted.is_empty() {
            return;
        }
        let root = root.to_path_buf();
        cx.spawn(async move |this, cx| {
            let gone: Vec<PathBuf> = cx
                .background_spawn(async move {
                    unlisted
                        .into_iter()
                        .filter(|path| saved_terminals::is_gone(path))
                        .collect()
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                // Listed again meanwhile, or already forgotten, it stays.
                let still = this.unlisted_saves(&root);
                for path in gone.iter().filter(|path| still.contains(path)) {
                    this.forget_saved_terminals(path, cx);
                }
            });
        })
        .detach();
    }

    /// The worktrees of `root` with saved terminals that Git doesn't list.
    fn unlisted_saves(&self, root: &Path) -> Vec<PathBuf> {
        let Some(loaded) = &self.saves.loaded else {
            return Vec::new();
        };
        let listed = |path: &Path| {
            self.project(root)
                .is_some_and(|p| p.worktrees.iter().any(|w| w.entry.path == path && !w.gone))
        };
        loaded
            .values()
            .filter(|saved| saved.project == root && !listed(&saved.path))
            .map(|saved| saved.path.clone())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_newer_save_is_never_replaced_by_an_older_one() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path();
        let newest = Mutex::default();
        let worktree = |lines: &str| SavedWorktree {
            version: saved_terminals::VERSION,
            path: "/w".into(),
            project: "/w".into(),
            saved_at: 0,
            shown: None,
            terminals: vec![SavedTerminal {
                history: None,
                number: 1,
                cwd: None,
                lines: lines.into(),
                running: None,
            }],
        };
        write_all(
            folder,
            &newest,
            2,
            vec![("/w".into(), Some(worktree("new")))],
        );
        write_all(
            folder,
            &newest,
            1,
            vec![("/w".into(), Some(worktree("old")))],
        );
        let loaded = saved_terminals::load_all(folder);
        assert_eq!(&*loaded[Path::new("/w")].terminals[0].lines, "new");
    }

    #[test]
    fn mismatched_or_newer_terminal_files_cannot_be_overwritten_or_removed() {
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from("/test");
        let path = saved_terminals::file(dir.path(), &root);
        let mut saved = SavedWorktree {
            version: saved_terminals::VERSION + 1,
            path: root.clone(),
            project: root.clone(),
            saved_at: 0,
            shown: None,
            terminals: Vec::new(),
        };
        let newer = serde_json::to_vec(&saved).unwrap();
        saved.version = saved_terminals::VERSION;
        for bytes in [
            newer,
            br#"{"version":99,"path":{},"terminals":false}"#.to_vec(),
            br#"{"version":100,"terminals":false}"#.to_vec(),
            br#"{"version":1,"path":"/other"}"#.to_vec(),
        ] {
            std::fs::write(&path, &bytes).unwrap();
            for replacement in [None, Some(saved.clone())] {
                assert_eq!(
                    write_all(
                        dir.path(),
                        &Mutex::default(),
                        1,
                        vec![(root.clone(), replacement)]
                    )
                    .failed
                    .into_iter()
                    .map(|(path, _)| path)
                    .collect::<Vec<_>>(),
                    vec![root.clone()]
                );
                assert_eq!(std::fs::read(&path).unwrap(), bytes);
            }
        }
    }

    #[test]
    fn damaged_saves_are_backed_up_once_and_saving_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let root = PathBuf::from("/test");
        let file = saved_terminals::file(dir.path(), &root);
        let history = Mutex::default();
        let write = |n| {
            write_all(
                dir.path(),
                &history,
                n,
                vec![(
                    root.clone(),
                    Some(SavedWorktree {
                        version: 1,
                        path: root.clone(),
                        project: root.clone(),
                        saved_at: n as i64,
                        shown: None,
                        terminals: Vec::new(),
                    }),
                )],
            )
        };
        let first = write(1);
        assert!(first.failed.is_empty() && first.kept.is_empty());
        std::fs::write(&file, b"{truncated").unwrap();
        let recovered = write(2);
        assert!(recovered.failed.is_empty());
        assert_eq!(recovered.kept.len(), 1);
        let again = write(3);
        assert!(again.failed.is_empty() && again.kept.is_empty());
        assert_eq!(saved_terminals::load_all(dir.path())[&root].saved_at, 3);
        let backups: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|s| s == "bad"))
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(std::fs::read(&backups[0]).unwrap(), b"{truncated");
    }

    #[test]
    fn a_failure_that_repeats_is_said_once_until_a_save_works() {
        let dir = tempfile::tempdir().unwrap();
        let mut saves = Saves::new(&dir.path().join("config.json"));
        let path = PathBuf::from("/w");
        saves.own(&path);
        let failed = |message: &str| Report {
            failed: vec![(path.clone(), message.to_string())],
            ..Report::default()
        };
        assert_eq!(saves.take_report(failed("full")), ["full"]);
        assert!(matches!(saves.owned[&path], Written::Unknown));
        assert!(saves.take_report(failed("full")).is_empty());
        // A different reason is said.
        assert_eq!(saves.take_report(failed("gone")), ["gone"]);
        // After a save that works, the same failure is said again.
        let saved = Report {
            saved: vec![path.clone()],
            ..Report::default()
        };
        assert!(saves.take_report(saved).is_empty());
        assert_eq!(saves.take_report(failed("gone")), ["gone"]);
        // Damaged saves kept aside are always said.
        let kept = Report {
            kept: vec!["kept".into()],
            ..Report::default()
        };
        assert_eq!(saves.take_report(kept), ["kept"]);
    }

    #[test]
    fn the_time_saved_reads_as_a_day_and_time() {
        let shown = saved_when(1_797_000_000);
        // "12 Dec 03:20" in UTC; the day and hour depend on the zone.
        assert!(shown.len() >= 11, "{shown}");
        assert!(shown.contains(':'), "{shown}");
    }

    #[test]
    fn content_leaves_out_when_it_was_saved() {
        let a = SavedWorktree {
            version: 1,
            path: "/w".into(),
            project: "/w".into(),
            saved_at: 1,
            shown: None,
            terminals: Vec::new(),
        };
        let b = SavedWorktree {
            saved_at: 2,
            ..a.clone()
        };
        assert!(unchanged(&a, &b));
        let c = SavedWorktree {
            shown: Some(0),
            ..a.clone()
        };
        assert!(!unchanged(&a, &c));
    }
}
