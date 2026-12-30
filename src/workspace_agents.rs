//! Keeping track of what each terminal runs, so a restored terminal can have
//! it typed back: the program in the foreground, and for a coding agent the
//! session it's in.
//!
//! Every [`WATCH_EVERY`] each terminal's foreground program is looked at,
//! which costs a few system calls unless it's new. Agents' sessions are
//! then looked for in their own files on a background thread, only for
//! agents that printed since last time or whose session isn't known yet:
//!
//! - Claude Code: transcripts that grow in step with one terminal's output.
//! - Codex: the rollout file it has open, else an unambiguous match for its folder.
//! - OpenCode: `opencode session list`, which starts a program, so only
//!   every [`OPENCODE_EVERY`].
//!
//! One lookup runs at a time; a tick that comes while one is running only
//! looks at the foreground programs.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant, SystemTime};

use gpui::{AppContext as _, Context, Entity, EntityId, WeakEntity};

use super::Workspace;
use crate::agents::{self, Agent, ClaudeFolder, ClaudeTerminal, Running, Transcript};
use crate::terminal::TerminalView;
use crate::terminal::foreground::{self, ProgramId};

/// How often foreground programs are looked at.
pub(super) const WATCH_EVERY: Duration = Duration::from_secs(3);
/// How often OpenCode is asked for its sessions.
const OPENCODE_EVERY: Duration = Duration::from_secs(30);

#[derive(Default)]
pub(super) struct AgentWatch {
    /// Lookups finished, for tests to wait on.
    #[cfg(test)]
    pub(super) lookups_done: usize,
    /// When each terminal was last looked at, to know whether it printed
    /// since.
    checked: HashMap<EntityId, Instant>,
    /// Claude's transcripts as last seen, by Claude home and folder.
    claude: HashMap<ClaudeKey, ClaudeFolder<EntityId>>,
    last_opencode: Option<Instant>,
    busy: bool,
}

/// An agent to look up: what the background thread needs to find its
/// session, and the terminal to give it to.
struct Lookup {
    view: WeakEntity<TerminalView>,
    agent: Agent,
    program: ProgramId,
    exe: Option<PathBuf>,
    /// Claude's or Codex's home folder.
    home: Option<PathBuf>,
    /// Whether the terminal printed since the last look.
    printed: bool,
    /// The session it's known to be in.
    session: Option<String>,
}

/// A Claude home and working folder.
type ClaudeKey = (PathBuf, PathBuf);

/// What the background thread found. Lookups are by their place in the
/// list it was given, which comes back with this.
#[derive(Default)]
struct Found {
    /// Each Claude folder's transcripts, with the lookups in it.
    claude: Vec<(ClaudeKey, Vec<Transcript>, Vec<usize>)>,
    /// Sessions found directly: lookup and id.
    sessions: Vec<(usize, String)>,
}

/// A skipped OpenCode tick must leave its last-output watermark alone.
fn can_check(agent: Option<Agent>, ask_opencode: bool) -> bool {
    agent != Some(Agent::OpenCode) || ask_opencode
}

impl Workspace {
    /// Looks at every terminal's foreground program, then looks for agents'
    /// sessions in the background.
    pub(super) fn watch_agents(&mut self, cx: &mut Context<Self>) {
        let views: Vec<Entity<TerminalView>> = self
            .sessions
            .values()
            .flat_map(|session| session.terminals().cloned())
            .collect();
        let now = Instant::now();
        let ask_opencode = self
            .agent_watch
            .last_opencode
            .is_none_or(|at| at.elapsed() >= OPENCODE_EVERY);
        let busy = self.agent_watch.busy;
        let mut lookups = Vec::new();
        let mut live = HashSet::new();
        for view in &views {
            live.insert(view.entity_id());
            let last = self.agent_watch.checked.get(&view.entity_id()).copied();
            let lookup = view.update(cx, |view, cx| {
                view.poll_foreground(cx);
                let printed = match (view.last_output(), last) {
                    (Some(output), Some(last)) => output > last,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                let foreground = view.foreground()?;
                let Some(Running::Agent {
                    agent,
                    session,
                    home,
                    ..
                }) = &foreground.running
                else {
                    return None;
                };
                let process = &foreground.process;
                let home =
                    agent.sessions_home(home.as_deref(), process.env_or_ours("HOME").as_deref());
                Some(Lookup {
                    view: cx.weak_entity(),
                    agent: *agent,
                    program: process.id,
                    exe: process.exe.clone(),
                    home,
                    printed,
                    session: session.clone(),
                })
            });
            if !busy && can_check(lookup.as_ref().map(|l| l.agent), ask_opencode) {
                self.agent_watch.checked.insert(view.entity_id(), now);
            }
            if let Some(lookup) = lookup {
                lookups.push(lookup);
            }
        }
        self.agent_watch.checked.retain(|id, _| live.contains(id));
        if busy {
            return;
        }
        // Claude is looked at whenever one runs, since telling two apart
        // needs each look; the others only when there's something new.
        let needs_fallback = lookups
            .iter()
            .any(|l| l.agent == Agent::Codex && l.session.is_none());
        lookups.retain(|l| match l.agent {
            Agent::Claude => true,
            Agent::Codex => l.printed || needs_fallback,
            Agent::OpenCode => ask_opencode && (l.printed || l.session.is_none()),
        });
        if lookups.is_empty() {
            self.agent_watch.claude.clear();
            return;
        }
        if lookups.iter().any(|l| l.agent == Agent::OpenCode) {
            self.agent_watch.last_opencode = Some(now);
        }
        self.agent_watch.busy = true;
        cx.spawn(async move |this, cx| {
            let (lookups, found) = cx
                .background_spawn(async move {
                    let found = look_up(&lookups);
                    (lookups, found)
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.agent_watch.busy = false;
                #[cfg(test)]
                {
                    this.agent_watch.lookups_done += 1;
                }
                this.apply_agent_lookups(&lookups, found, cx);
            });
        })
        .detach();
    }

    fn apply_agent_lookups(&mut self, lookups: &[Lookup], found: Found, cx: &mut Context<Self>) {
        // The terminal is told which program the id is for, in case it runs
        // another by now.
        let assign = |lookup: &Lookup, id: String, cx: &mut Context<Self>| {
            let _ = lookup
                .view
                .update(cx, |view, _| view.set_session(lookup.program, id));
        };
        for (ix, id) in found.sessions {
            if let Some(lookup) = lookups.get(ix) {
                assign(lookup, id, cx);
            }
        }
        let mut seen = HashSet::new();
        for (key, files, members) in found.claude {
            let members: Vec<&Lookup> = members.iter().filter_map(|&ix| lookups.get(ix)).collect();
            let terminals: Vec<ClaudeTerminal<EntityId>> = members
                .iter()
                .map(|lookup| ClaudeTerminal {
                    key: lookup.view.entity_id(),
                    started: lookup.program.started,
                    printed: lookup.printed,
                    session: lookup.session.clone(),
                })
                .collect();
            let folder = self.agent_watch.claude.entry(key.clone()).or_default();
            for (view, id) in folder.observe(&files, &terminals) {
                if let Some(lookup) = members.iter().find(|l| l.view.entity_id() == view) {
                    assign(lookup, id, cx);
                }
            }
            seen.insert(key);
        }
        self.agent_watch.claude.retain(|key, _| seen.contains(key));
    }
}

/// The background half: lists Claude's transcripts per folder, finds Codex's
/// rollouts and asks OpenCode.
fn look_up(lookups: &[Lookup]) -> Found {
    /// A lookup with the folder its process is in now.
    struct Process<'a> {
        lookup: &'a Lookup,
        cwd: Option<PathBuf>,
    }
    let processes: Vec<Process> = lookups
        .iter()
        .map(|lookup| Process {
            lookup,
            cwd: foreground::current_dir(lookup.program.pid),
        })
        .collect();
    let mut found = Found::default();
    let mut claude: HashMap<ClaudeKey, Vec<usize>> = HashMap::new();
    for (ix, process) in processes.iter().enumerate() {
        let Lookup {
            agent,
            program,
            exe,
            home,
            session,
            ..
        } = process.lookup;
        let Some(cwd) = &process.cwd else {
            continue;
        };
        // The process may have ended, and its ID gone to another, or become
        // another program since.
        if !program.is_current() {
            continue;
        }
        match agent {
            Agent::Claude => {
                if let Some(home) = home {
                    claude
                        .entry((home.clone(), cwd.clone()))
                        .or_default()
                        .push(ix);
                }
            }
            Agent::Codex => {
                let Some(home) = home else { continue };
                let open: Vec<PathBuf> = foreground::process_tree(program.pid, 16)
                    .into_iter()
                    .flat_map(foreground::open_paths)
                    .collect();
                // Only when no other Codex may be in the same folder.
                let allow_fallback = session.is_none()
                    && !processes.iter().enumerate().any(|(other, p)| {
                        other != ix
                            && p.lookup.agent == Agent::Codex
                            && p.cwd.as_ref().is_none_or(|dir| dir == cwd)
                    });
                if let Some(id) =
                    agents::codex_session(home, cwd, program.started, &open, allow_fallback)
                {
                    found.sessions.push((ix, id));
                }
            }
            Agent::OpenCode => {
                let Some(exe) = exe else { continue };
                // A JS wrapper's executable is node, which would treat
                // "session" as a script in the worktree.
                if !matches!(
                    exe.file_name().and_then(|n| n.to_str()),
                    Some("opencode" | "opencode.exe")
                ) {
                    continue;
                }
                if let Some(id) = agents::opencode_session(exe, cwd, program.started) {
                    found.sessions.push((ix, id));
                }
            }
        }
    }
    for ((home, cwd), members) in claude {
        let since = members
            .iter()
            .filter_map(|&ix| lookups.get(ix))
            .map(|lookup| lookup.program.started)
            .min()
            .unwrap_or_else(SystemTime::now);
        let files = agents::claude_project_dir(&home, &cwd)
            .map(|dir| agents::claude_transcripts(&dir, since))
            .unwrap_or_default();
        found.claude.push(((home, cwd), files, members));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttled_opencode_output_stays_pending_until_checked() {
        let start = Instant::now();
        let output = start + WATCH_EVERY;
        let mut checked = start;
        for tick in 1..=10 {
            let elapsed = WATCH_EVERY * tick;
            if can_check(Some(Agent::OpenCode), elapsed >= OPENCODE_EVERY) {
                assert!(output > checked);
                checked = start + elapsed;
            }
        }
        assert_eq!(checked, start + OPENCODE_EVERY);
    }
}
