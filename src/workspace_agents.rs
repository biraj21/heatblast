//! Keeping track of what each terminal runs, so a restored terminal can have
//! it typed back: the program in the foreground, and for a coding agent the
//! session it's in.
//!
//! Every [`WATCH_EVERY`] each terminal's foreground program is looked at,
//! which costs a system call or two unless it's new. Agents' sessions are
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
use crate::terminal::{TerminalView, foreground};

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
    claude: HashMap<ClaudeKey, ClaudeFolder>,
    last_opencode: Option<Instant>,
    busy: bool,
}

/// An agent to look up, as sent to the background thread.
struct Lookup {
    view: usize,
    agent: Agent,
    pid: i32,
    started: SystemTime,
    exe: Option<PathBuf>,
    /// Claude's or Codex's home folder.
    home: Option<PathBuf>,
    printed: bool,
    known: bool,
}

/// An agent's process, as the background thread gets it: agent, process
/// ID, start, program and home folder.
type Job = (
    Agent,
    i32,
    SystemTime,
    Option<PathBuf>,
    Option<PathBuf>,
    bool,
);
/// A Claude home and working folder.
type ClaudeKey = (PathBuf, PathBuf);

/// What the background thread found.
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
        for (ix, view) in views.iter().enumerate() {
            live.insert(view.entity_id());
            let last = self.agent_watch.checked.get(&view.entity_id()).copied();
            let lookup = view.update(cx, |view, _| {
                view.poll_foreground();
                let printed = match (view.last_output(), last) {
                    (Some(output), Some(last)) => output > last,
                    (Some(_), None) => true,
                    (None, _) => false,
                };
                let foreground = view.foreground()?;
                let Some(Running::Agent { agent, session, .. }) = &foreground.running else {
                    return None;
                };
                let process = &foreground.process;
                // macOS hides the environment of its own protected programs,
                // such as a wrapper run by `/bin/sh`. Terminals inherit
                // Heatblast's, so that's the best guess then.
                let env = |name: &str| {
                    if process.env.is_empty() {
                        std::env::var_os(name)
                    } else {
                        process.env(name).cloned()
                    }
                };
                let home = match agent {
                    Agent::Claude => agents::claude_home(
                        env("CLAUDE_CONFIG_DIR").as_deref(),
                        env("HOME").as_deref(),
                    ),
                    Agent::Codex => {
                        agents::codex_home(env("CODEX_HOME").as_deref(), env("HOME").as_deref())
                    }
                    Agent::OpenCode => None,
                };
                Some(Lookup {
                    view: ix,
                    agent: *agent,
                    pid: process.pid,
                    started: process.started,
                    exe: process.exe.clone(),
                    home,
                    printed,
                    known: session.is_some(),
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
        let needs_fallback = lookups.iter().any(|l| l.agent == Agent::Codex && !l.known);
        lookups.retain(|l| match l.agent {
            Agent::Claude => true,
            Agent::Codex => l.printed || needs_fallback,
            Agent::OpenCode => ask_opencode && (l.printed || !l.known),
        });
        if lookups.is_empty() {
            self.agent_watch.claude.clear();
            return;
        }
        if lookups.iter().any(|l| l.agent == Agent::OpenCode) {
            self.agent_watch.last_opencode = Some(now);
        }
        self.agent_watch.busy = true;
        let views: Vec<_> = views.iter().map(Entity::downgrade).collect();
        let started: Vec<(i32, SystemTime)> = lookups.iter().map(|l| (l.pid, l.started)).collect();
        let jobs: Vec<Job> = lookups
            .iter()
            .map(|l| {
                (
                    l.agent,
                    l.pid,
                    l.started,
                    l.exe.clone(),
                    l.home.clone(),
                    !l.known,
                )
            })
            .collect();
        cx.spawn(async move |this, cx| {
            let found = cx.background_spawn(async move { look_up(jobs) }).await;
            let _ = this.update(cx, |this, cx| {
                this.agent_watch.busy = false;
                #[cfg(test)]
                {
                    this.agent_watch.lookups_done += 1;
                }
                this.apply_agent_lookups(&views, &lookups, &started, found, cx);
            });
        })
        .detach();
    }

    fn apply_agent_lookups(
        &mut self,
        views: &[WeakEntity<TerminalView>],
        lookups: &[Lookup],
        started: &[(i32, SystemTime)],
        found: Found,
        cx: &mut Context<Self>,
    ) {
        let assign = |lookup: usize, id: String, cx: &mut Context<Self>| {
            let (pid, started) = started[lookup];
            let _ = views[lookups[lookup].view]
                .update(cx, |view, _| view.set_session(pid, started, id));
        };
        for (lookup, id) in found.sessions {
            assign(lookup, id, cx);
        }
        let mut seen = HashSet::new();
        for (key, files, members) in found.claude {
            let terminals: Vec<ClaudeTerminal<usize>> = members
                .iter()
                .map(|&ix| ClaudeTerminal {
                    key: ix,
                    started: lookups[ix].started,
                    printed: lookups[ix].printed,
                    known: lookups[ix].known,
                })
                .collect();
            let folder = self.agent_watch.claude.entry(key.clone()).or_default();
            for (ix, id) in folder.observe(&files, &terminals) {
                assign(ix, id, cx);
            }
            seen.insert(key);
        }
        self.agent_watch.claude.retain(|key, _| seen.contains(key));
    }
}

/// The background half: lists Claude's transcripts per folder, finds Codex's
/// rollouts and asks OpenCode.
fn look_up(jobs: Vec<Job>) -> Found {
    let mut found = Found::default();
    let mut claude: HashMap<ClaudeKey, Vec<usize>> = HashMap::new();
    let folders: Vec<_> = jobs
        .iter()
        .map(|job| foreground::current_dir(job.1))
        .collect();
    for (ix, (agent, pid, started, exe, home, unknown)) in jobs.iter().enumerate() {
        let Some(cwd) = folders[ix].clone() else {
            continue;
        };
        // The process may have ended, and its ID gone to another, since.
        if foreground::start_time(*pid) != Some(*started) {
            continue;
        }
        match agent {
            Agent::Claude => {
                if let Some(home) = home {
                    claude.entry((home.clone(), cwd)).or_default().push(ix);
                }
            }
            Agent::Codex => {
                let Some(home) = home else { continue };
                let open: Vec<PathBuf> = foreground::process_tree(*pid, 16)
                    .into_iter()
                    .flat_map(foreground::open_paths)
                    .collect();
                let allow_fallback = *unknown
                    && !jobs.iter().enumerate().any(|(other, job)| {
                        other != ix
                            && job.0 == Agent::Codex
                            && folders[other].as_ref().is_none_or(|p| p == &cwd)
                    });
                if let Some(id) = agents::codex_session(home, &cwd, *started, &open, allow_fallback)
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
                if let Some(id) = agents::opencode_session(exe, &cwd, *started) {
                    found.sessions.push((ix, id));
                }
            }
        }
    }
    for ((home, cwd), members) in claude {
        let since = members
            .iter()
            .map(|&ix| jobs[ix].2)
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
