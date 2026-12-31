//! What the program in a terminal says it's doing. Coding agents report it
//! themselves, with OSC 7501, the program status protocol
//! (<https://www.superlogical.com/rex/docs/build/program-status>), so
//! nothing here is guessed from what's printed. Claude Code, Codex and
//! OpenCode ask whether the terminal understands it as they start.
//!
//! A report can also carry a title and a message, which aren't shown, and
//! so aren't read.

/// What a program that asks whether reports are understood is sent.
pub const ANSWER: &str =
    "\x1b]7501;?:states=idle,working,done,blocked,error:kinds=permission,question,auth\x1b\\";

/// How many things one program can report on at once. Past that the one
/// it said nothing about for longest is dropped.
const MAX_RECORDS: usize = 256;

/// How hot a flame burns: what an agent is doing, the one that most wants
/// you last.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Heat {
    /// Open, with nothing to do.
    Quiet,
    Working,
    /// Finished, and not looked at yet.
    Done,
    /// The same, but it stopped on an error.
    Failed,
    /// It asked something, and waits for the answer.
    NeedsYou,
}

/// A state a program reports. Idle can mean it was cancelled, so it isn't
/// the same as done.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    Idle,
    Working,
    Done,
    Blocked,
    Error,
}

/// The one agent that never says it's done. It goes idle instead, so from
/// it, and only from it, idle after working counts. That can't be told from
/// being cancelled, but whoever cancels it is looking at it.
const ONLY_GOES_IDLE: &str = "opencode";

#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// Are reports understood?
    Query,
    Report(Report),
}

#[derive(Debug, PartialEq, Eq)]
pub struct Report {
    /// What it's about, as a path (`build/tests`). Empty for the program.
    id: String,
    app: Option<String>,
    /// `None` takes back what was said about `id` and all beneath it.
    state: Option<State>,
}

/// Reads what follows `OSC 7501 ;`. It's anyone's output, so what doesn't
/// follow the protocol is ignored.
pub fn parse(body: &[u8]) -> Option<Message> {
    let body = String::from_utf8_lossy(body);
    if body.trim() == "?" {
        return Some(Message::Query);
    }
    let (mut id, mut app, mut state) = (None, None, None);
    for (key, value) in body.split(':').filter_map(|pair| pair.split_once('=')) {
        let value = value.trim();
        if !value.bytes().all(|b| is_word(b) || b"/=,".contains(&b)) {
            continue;
        }
        match key.trim() {
            "id" => id = Some(value),
            "app" => app = Some(value).filter(|app| is_name(app)),
            "state" => state = Some(value),
            _ => {}
        }
    }
    let state = match state? {
        "idle" => Some(State::Idle),
        "working" => Some(State::Working),
        "done" => Some(State::Done),
        "blocked" => Some(State::Blocked),
        "error" => Some(State::Error),
        "clear" => None,
        _ => return None,
    };
    if id.is_some_and(|id| {
        id.len() > 128 || id.split('/').count() > 8 || !id.split('/').all(is_name)
    }) {
        return None;
    }
    Some(Message::Report(Report {
        id: id.unwrap_or_default().to_string(),
        app: app.map(str::to_string),
        state,
    }))
}

fn is_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_.+-".contains(&byte)
}

fn is_name(name: &str) -> bool {
    (1..=32).contains(&name.len()) && name.bytes().all(is_word)
}

struct Record {
    id: String,
    app: Option<String>,
    state: State,
    /// It finished ([`Heat::Done`]) or failed, and wasn't looked at since.
    unseen: Option<Heat>,
}

impl Record {
    fn is_busy(&self) -> bool {
        matches!(self.state, State::Working | State::Blocked)
    }

    fn heat(&self) -> Heat {
        match self.state {
            State::Blocked => Heat::NeedsYou,
            State::Working => Heat::Working,
            _ => self.unseen.unwrap_or(Heat::Quiet),
        }
    }
}

/// What a terminal's program last reported.
#[derive(Default)]
pub struct Reports {
    /// The latest last.
    records: Vec<Record>,
    /// The process group in front when they came, or `None` once it's gone.
    /// They're only true for as long as it runs, as an agent that's killed
    /// can't take them back.
    from: Option<i32>,
    /// What a program that's gone finished, if that wasn't looked at, and
    /// its name. The next program's records are its own.
    left: Option<(Heat, Option<String>)>,
}

impl Reports {
    /// Takes in a report. `front` is the process group in front, or `None`
    /// at the shell's prompt, where the program that sent it is gone.
    pub fn apply(&mut self, report: Report, front: Option<i32>) {
        let Report { id, app, state } = report;
        // Two that a script runs in turn share its process group, but not
        // their name.
        let renamed = id.is_empty()
            && app.is_some()
            && self
                .records
                .iter()
                .any(|r| r.id.is_empty() && r.app.is_some() && r.app != app);
        if self.from != front || renamed {
            self.program_gone();
            self.from = front;
        }
        let Some(state) = state else {
            // Without an id, it's about everything in the terminal.
            if id.is_empty() {
                self.left = None;
            }
            self.records.retain(|r| {
                !id.is_empty()
                    && r.id
                        .strip_prefix(&id)
                        .is_none_or(|rest| !rest.is_empty() && !rest.starts_with('/'))
            });
            return;
        };
        // What finished is told by its own record. Another one, such as a
        // question that comes and goes, says nothing about it.
        let at = self.records.iter().position(|r| r.id == id);
        let before = at.map(|at| self.records.remove(at));
        let was = before.as_ref().map(|r| r.state);
        let name = app.as_deref().or_else(|| self.app(&id));
        let unseen = match state {
            State::Working | State::Blocked => None,
            State::Done if was != Some(State::Done) => Some(Heat::Done),
            State::Error if was != Some(State::Error) => Some(Heat::Failed),
            State::Idle if was == Some(State::Working) && name == Some(ONLY_GOES_IDLE) => {
                Some(Heat::Done)
            }
            _ => before.and_then(|r| r.unseen),
        };
        if self.records.len() == MAX_RECORDS {
            self.records.remove(0);
        }
        self.records.push(Record {
            id,
            app,
            state,
            unseen,
        });
        if front.is_none() {
            self.program_gone();
        }
    }

    /// Drops what a program that's no longer in front said.
    pub fn only_from(&mut self, front: Option<i32>) {
        if self.from != front {
            self.program_gone();
        }
    }

    /// All that's left is that it finished, if that wasn't seen.
    fn program_gone(&mut self) {
        let finished = self.records.iter().filter(|r| r.unseen.is_some());
        if let Some(record) = finished.max_by_key(|r| r.unseen) {
            let app = self.app(&record.id).map(str::to_string);
            self.left = record.unseen.map(|heat| (heat, app));
        }
        self.records.clear();
        self.from = None;
    }

    /// The terminal was reset.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// The terminal is being looked at.
    pub fn look(&mut self) {
        self.left = None;
        for record in &mut self.records {
            record.unseen = None;
        }
    }

    /// How hot the terminal is, and the program's name for itself, or
    /// `None` if nothing in it reports. A program that has finished one
    /// thing and still works on another is working.
    pub fn heat(&self) -> Option<(Heat, Option<&str>)> {
        let left = self.left.as_ref();
        let left = left.map(|(heat, app)| (false, *heat, app.as_deref()));
        let records = self.records.iter();
        let (_, heat, app) = left
            .into_iter()
            .chain(records.map(|r| (r.is_busy(), r.heat(), self.app(&r.id))))
            .max_by_key(|(busy, heat, _)| (*busy, *heat))?;
        Some((heat, app))
    }

    /// The name given with the record of `id`, or else with what that's
    /// beneath.
    fn app(&self, mut id: &str) -> Option<&str> {
        loop {
            let named = self.records.iter().find(|r| r.id == id);
            if let Some(app) = named.and_then(|r| r.app.as_deref()) {
                return Some(app);
            }
            if id.is_empty() {
                return None;
            }
            id = id.rsplit_once('/').map_or("", |(above, _)| above);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AGENT: Option<i32> = Some(7);

    fn apply(reports: &mut Reports, body: &str) {
        match parse(body.as_bytes()) {
            Some(Message::Report(report)) => reports.apply(report, AGENT),
            other => panic!("{body:?} is {other:?}"),
        }
    }

    /// The heat after each of `bodies`, sent in turn.
    fn heats(bodies: &[&str]) -> Vec<Option<Heat>> {
        let mut reports = Reports::default();
        bodies
            .iter()
            .map(|body| {
                apply(&mut reports, body);
                reports.heat().map(|(heat, _)| heat)
            })
            .collect()
    }

    /// What each agent sent when it was tried, in order.
    #[test]
    fn follows_each_agent() {
        use Heat::*;
        assert_eq!(
            heats(&[
                "state=idle:app=claude-code",
                "state=working:app=claude-code",
                "state=blocked:app=claude-code:kind=permission:msg=YXBwcm92ZQ==",
                "state=working:app=claude-code",
                "state=done:app=claude-code",
            ]),
            [Quiet, Working, NeedsYou, Working, Done].map(Some)
        );
        assert_eq!(
            heats(&[
                "state=blocked:app=codex:kind=permission:id=startup/trust",
                "state=clear:id=startup/trust",
                "state=idle:app=codex",
                "state=working:app=codex",
                "state=done:app=codex",
                "state=idle:app=codex",
                "state=clear",
            ]),
            [
                Some(NeedsYou),
                None,
                Some(Quiet),
                Some(Working),
                Some(Done),
                Some(Done),
                None,
            ]
        );
        assert_eq!(
            heats(&[
                "state=idle:app=opencode",
                "state=working:app=opencode:title=TmV3",
                "state=working:id=ses_d3462f:app=opencode",
                "state=blocked:kind=permission:app=opencode",
                "state=working:app=opencode",
                "state=clear:id=ses_d3462f",
                "state=idle:app=opencode",
            ]),
            [Quiet, Working, Working, NeedsYou, Working, Working, Done].map(Some)
        );
    }

    /// Cancelled, an agent goes idle, as the protocol asks.
    #[test]
    fn cancelled_is_not_done() {
        use Heat::*;
        for app in ["claude-code", "codex", "another"] {
            let report = |state: &str| format!("state={state}:app={app}");
            let [working, blocked, idle] = ["working", "blocked", "idle"].map(report);
            assert_eq!(heats(&[&working, &idle]), [Working, Quiet].map(Some));
            assert_eq!(
                heats(&[&working, &blocked, &idle]),
                [Working, NeedsYou, Quiet].map(Some)
            );
        }
        // OpenCode's idle is its done, but not from a question.
        assert_eq!(
            heats(&["state=blocked:app=opencode", "state=idle:app=opencode"]),
            [NeedsYou, Quiet].map(Some)
        );
    }

    /// A question about something else comes and goes.
    #[test]
    fn what_was_seen_stays_seen() {
        let mut reports = Reports::default();
        let mut after = |body: &str, look: bool| {
            apply(&mut reports, body);
            if look {
                reports.look();
            }
            reports.heat().map(|(heat, _)| heat)
        };
        let (ask, answered) = ("state=blocked:app=codex:id=ask", "state=clear:id=ask");
        after("state=working:app=codex", false);
        // Not seen yet, it's still done once the question is gone.
        assert_eq!(after("state=done:app=codex", false), Some(Heat::Done));
        assert_eq!(after(ask, false), Some(Heat::NeedsYou));
        assert_eq!(after(answered, false), Some(Heat::Done));
        // Seen, it isn't news again.
        assert_eq!(after(ask, true), Some(Heat::NeedsYou));
        assert_eq!(after(answered, false), Some(Heat::Quiet));
        // The next time it finishes is.
        assert_eq!(after("state=working:app=codex", false), Some(Heat::Working));
        assert_eq!(after("state=done:app=codex", false), Some(Heat::Done));
    }

    #[test]
    fn working_on_one_thing_with_another_done() {
        let mut reports = Reports::default();
        apply(&mut reports, "state=working:app=codex");
        apply(&mut reports, "state=done:id=tests");
        assert_eq!(reports.heat(), Some((Heat::Working, Some("codex"))));
        // What finished keeps its name when the rest is gone.
        reports.only_from(None);
        assert_eq!(reports.heat(), Some((Heat::Done, Some("codex"))));
    }

    /// Codex finishes and exits, then Claude starts in the same terminal.
    #[test]
    fn a_new_agent_has_not_finished_anything() {
        let send = |reports: &mut Reports, body: &str, front| match parse(body.as_bytes()) {
            Some(Message::Report(report)) => reports.apply(report, front),
            other => panic!("{other:?}"),
        };
        // Each in a process group of its own, as typed at a prompt, or both
        // in one, as a script runs them.
        for claude in [Some(8), AGENT] {
            let mut reports = Reports::default();
            apply(&mut reports, "state=working:app=codex");
            apply(&mut reports, "state=done:app=codex");
            send(&mut reports, "state=idle:app=claude-code", claude);
            assert_eq!(reports.heat(), Some((Heat::Done, Some("codex"))));
            send(&mut reports, "state=working:app=claude-code", claude);
            assert_eq!(reports.heat(), Some((Heat::Working, Some("claude-code"))));
            // Cancelled: still only what Codex did.
            send(&mut reports, "state=idle:app=claude-code", claude);
            assert_eq!(reports.heat(), Some((Heat::Done, Some("codex"))));
            reports.look();
            assert_eq!(reports.heat(), Some((Heat::Quiet, Some("claude-code"))));
            // Its own goes before the other's.
            send(&mut reports, "state=done:app=claude-code", claude);
            assert_eq!(reports.heat(), Some((Heat::Done, Some("claude-code"))));
        }
    }

    #[test]
    fn done_until_looked_at() {
        let mut reports = Reports::default();
        apply(&mut reports, "state=working:app=codex");
        // Looking doesn't put out one that's working, or waiting for you.
        reports.look();
        assert_eq!(reports.heat(), Some((Heat::Working, Some("codex"))));
        apply(&mut reports, "state=blocked:app=codex");
        reports.look();
        assert_eq!(reports.heat(), Some((Heat::NeedsYou, Some("codex"))));

        apply(&mut reports, "state=error:app=codex");
        assert_eq!(reports.heat(), Some((Heat::Failed, Some("codex"))));
        reports.look();
        assert_eq!(reports.heat(), Some((Heat::Quiet, Some("codex"))));
        // Said again, it's nothing new.
        apply(&mut reports, "state=error:app=codex");
        assert_eq!(reports.heat(), Some((Heat::Quiet, Some("codex"))));
    }

    /// An agent that's killed says nothing, so its reports go with it.
    #[test]
    fn goes_out_with_the_program() {
        for state in ["idle", "working", "blocked"] {
            let mut reports = Reports::default();
            apply(&mut reports, &format!("state={state}"));
            reports.only_from(AGENT);
            assert!(reports.heat().is_some());
            // At the prompt, and with another program in front.
            for front in [None, Some(8)] {
                let mut reports = Reports::default();
                apply(&mut reports, &format!("state={state}"));
                reports.only_from(front);
                assert_eq!(reports.heat(), None, "{state}");
            }
        }
        // One that did its job and left still wants a look.
        let mut reports = Reports::default();
        apply(&mut reports, "state=done:app=codex");
        reports.only_from(None);
        assert_eq!(reports.heat(), Some((Heat::Done, Some("codex"))));
        reports.look();
        assert_eq!(reports.heat(), None);
    }

    /// Its last report can be read after it's gone.
    #[test]
    fn a_report_read_at_the_prompt() {
        let send = |body: &str| {
            let Some(Message::Report(report)) = parse(body.as_bytes()) else {
                panic!("{body}");
            };
            let mut reports = Reports::default();
            reports.apply(report, None);
            reports.heat().map(|(heat, _)| heat)
        };
        assert_eq!(send("state=done"), Some(Heat::Done));
        assert_eq!(send("state=working"), None);
        assert_eq!(send("state=blocked"), None);
    }

    #[test]
    fn clearing_takes_what_is_beneath() {
        let mut reports = Reports::default();
        for id in ["build", "build/tests", "builder"] {
            apply(&mut reports, &format!("state=working:id={id}"));
        }
        apply(&mut reports, "state=clear:id=build");
        let left: Vec<&str> = reports.records.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(left, ["builder"]);
        apply(&mut reports, "state=clear");
        assert!(reports.records.is_empty());
    }

    #[test]
    fn named_by_what_it_is_beneath() {
        let mut reports = Reports::default();
        apply(&mut reports, "state=working:app=codex");
        apply(&mut reports, "state=blocked:id=a/b");
        assert_eq!(reports.heat(), Some((Heat::NeedsYou, Some("codex"))));
        apply(&mut reports, "state=idle:id=a:app=helper");
        assert_eq!(reports.heat(), Some((Heat::NeedsYou, Some("helper"))));
    }

    #[test]
    fn keeps_only_so_many() {
        let mut reports = Reports::default();
        for n in 0..MAX_RECORDS + 10 {
            apply(&mut reports, &format!("state=idle:id=n{n}"));
        }
        assert_eq!(reports.records.len(), MAX_RECORDS);
        assert_eq!(reports.records[0].id, "n10");
    }

    #[test]
    fn reads_only_what_follows_the_protocol() {
        assert_eq!(parse(b"?"), Some(Message::Query));
        // The answer, printed back, isn't a question.
        assert_eq!(parse(b"?:states=idle"), None);
        let report = |id: &str, app: Option<&str>, state| {
            Some(Message::Report(Report {
                id: id.into(),
                app: app.map(Into::into),
                state,
            }))
        };
        let working = Some(State::Working);
        for body in [
            " state = working : app = codex ",
            "app=codex:progress=40:new=thing:junk:state=working",
            "state=idle:state=working:app=codex",
            "state=working:app=codex:state=w\u{f6}",
        ] {
            assert_eq!(parse(body.as_bytes()), report("", Some("codex"), working));
        }
        assert_eq!(parse(b"state=working:app=a b"), report("", None, working));
        assert_eq!(parse(b"state=clear:id=a/b"), report("a/b", None, None));
        let deep = format!("state=idle:id={}", ["a"; 9].join("/"));
        let long = format!("state=idle:id={}", "a".repeat(33));
        for body in [
            "",
            "app=codex",
            "state=",
            "state=Working",
            "state=busy",
            "state=idle:id=",
            "state=idle:id=a//b",
            deep.as_str(),
            long.as_str(),
        ] {
            assert_eq!(parse(body.as_bytes()), None, "{body:?}");
        }
    }
}
