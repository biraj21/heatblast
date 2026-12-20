//! What a terminal is running, so a restored terminal can have it typed at
//! its prompt again, ready for Enter.
//!
//! - A plain program, such as `pnpm run dev`, is rebuilt from its arguments
//!   and quoted for the shell.
//! - A coding agent (Claude Code, Codex, OpenCode) comes back as its resume
//!   command with the session it was in, never as the command that started
//!   it, which would start a new session.
//!
//! Session ids come from the agent's arguments, or from the files each
//! agent keeps its sessions in. Those formats are the agents' own and may
//! change, so each lookup is small, tested, and falls back to the agent's
//! own picker (`claude --resume`, `codex resume`) when it can't tell.
//!
//! Nothing here runs anything it types back. Every piece that's typed is
//! checked first: session ids against a strict pattern, flag values against
//! a narrow alphabet, and whole lines for control characters.

use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::{Deserialize, Serialize};

/// The longest command line typed back.
const MAX_LINE: usize = 4096;
/// Slack when comparing a file's times with a process's start: clocks and
/// timestamps round differently.
const SLACK: Duration = Duration::from_secs(5);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    Claude,
    Codex,
    OpenCode,
}

impl Agent {
    /// The agent a program's name is, without an extension a wrapper adds
    /// (`codex.js`).
    fn from_name(name: &str) -> Option<Self> {
        let name = name
            .strip_suffix(".js")
            .or_else(|| name.strip_suffix(".mjs"))
            .or_else(|| name.strip_suffix(".cjs"))
            .or_else(|| name.strip_suffix(".exe"))
            .unwrap_or(name);
        match name {
            "claude" => Some(Agent::Claude),
            "codex" => Some(Agent::Codex),
            "opencode" => Some(Agent::OpenCode),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::OpenCode => "OpenCode",
        }
    }

    /// The command that starts it.
    fn program(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::OpenCode => "opencode",
        }
    }

    /// Whether `id` looks like one of this agent's session ids, and nothing
    /// else: it's typed into a shell.
    pub fn valid_session(self, id: &str) -> bool {
        match self {
            Agent::Claude | Agent::Codex => is_uuid(id),
            Agent::OpenCode => id.strip_prefix("ses_").is_some_and(|rest| {
                (1..=64).contains(&rest.len()) && rest.bytes().all(|b| b.is_ascii_alphanumeric())
            }),
        }
    }

    /// Subcommands that aren't an interactive session, such as `claude mcp`
    /// or `codex exec`. Those are typed back as they were.
    fn is_subcommand(self, word: &str) -> bool {
        let list: &[&str] = match self {
            Agent::Claude => &[
                "mcp",
                "config",
                "doctor",
                "update",
                "upgrade",
                "install",
                "setup-token",
                "migrate-installer",
                "plugin",
                "plugins",
                "auth",
                "login",
                "logout",
            ],
            Agent::Codex => &[
                "exec",
                "e",
                "review",
                "login",
                "logout",
                "mcp",
                "mcp-server",
                "app-server",
                "completion",
                "sandbox",
                "debug",
                "apply",
                "a",
                "cloud",
                "features",
                "help",
                "generate-ts",
            ],
            Agent::OpenCode => &[
                "run",
                "serve",
                "web",
                "session",
                "auth",
                "agent",
                "upgrade",
                "uninstall",
                "models",
                "stats",
                "export",
                "import",
                "github",
                "pr",
                "acp",
                "mcp",
                "debug",
                "attach",
                "completion",
                "generate",
            ],
        };
        list.contains(&word)
    }

    /// Flags worth keeping when resuming, such as the model or permission
    /// mode, as (flag, takes a value).
    fn kept_flags(self) -> &'static [(&'static str, bool)] {
        match self {
            Agent::Claude => &[
                ("--dangerously-skip-permissions", false),
                ("--allow-dangerously-skip-permissions", false),
                ("--permission-mode", true),
                ("--model", true),
            ],
            Agent::Codex => &[
                ("--dangerously-bypass-approvals-and-sandbox", false),
                ("--search", false),
                ("--full-auto", false),
                ("-m", true),
                ("--model", true),
                ("-s", true),
                ("--sandbox", true),
                ("-a", true),
                ("--ask-for-approval", true),
                ("-p", true),
                ("--profile", true),
            ],
            Agent::OpenCode => &[("--auto", false)],
        }
    }
}

/// `8-4-4-4-12` hex digits.
fn is_uuid(id: &str) -> bool {
    let bytes = id.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(i, &b)| match i {
            8 | 13 | 18 | 23 => b == b'-',
            _ => b.is_ascii_hexdigit(),
        })
}

/// A flag's value, kept only if it's made of characters that need no care
/// in a shell and can't start another flag.
fn valid_value(value: &str) -> bool {
    (1..=128).contains(&value.len())
        && !value.starts_with('-')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._:/@+=-".contains(&b))
}

/// What's running in a terminal, kept so it can be typed back.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Running {
    /// A program, as a command line quoted for the shell.
    Command { line: String },
    /// A coding agent, the session it's in if known, and flags to keep.
    Agent {
        agent: Agent,
        #[serde(default)]
        session: Option<String>,
        #[serde(default)]
        flags: Vec<String>,
    },
}

impl Running {
    /// The line to type at the prompt, if every part of it checks out.
    pub fn command_line(&self) -> Option<String> {
        let line = match self {
            Running::Command { line } if sensitive_command(line) => return None,
            Running::Command { line } => line.clone(),
            Running::Agent {
                agent,
                session,
                flags,
            } => {
                if session.as_deref().is_some_and(|s| !agent.valid_session(s))
                    || !valid_flags(*agent, flags)
                {
                    return None;
                }
                let mut words = vec![agent.program().to_string()];
                if *agent == Agent::Codex {
                    words.push("resume".into());
                }
                words.extend(flags.iter().cloned());
                match (agent, session) {
                    (Agent::Claude, Some(id)) => words.extend(["--resume".into(), id.clone()]),
                    (Agent::Claude, None) => words.push("--resume".into()),
                    (Agent::Codex, Some(id)) => words.push(id.clone()),
                    (Agent::OpenCode, Some(id)) => words.extend(["-s".into(), id.clone()]),
                    (Agent::Codex | Agent::OpenCode, None) => {}
                }
                words.join(" ")
            }
        };
        safe_line(&line).then_some(line)
    }

    /// Whether what was read from a file can be typed back.
    pub fn is_valid(&self) -> bool {
        self.command_line().is_some()
    }

    /// What was running, for the note above a restored prompt.
    pub fn label(&self) -> String {
        match self {
            Running::Command { line } => {
                let mut chars = line.chars();
                let short: String = chars.by_ref().take(60).collect();
                if chars.next().is_some() {
                    format!("{short}…")
                } else {
                    short
                }
            }
            Running::Agent {
                agent,
                session: Some(id),
                ..
            } => format!("{} session {}", agent.label(), &id[..id.len().min(8)]),
            Running::Agent { agent, .. } => agent.label().to_string(),
        }
    }

    #[cfg(test)]
    pub fn agent(&self) -> Option<Agent> {
        match self {
            Running::Agent { agent, .. } => Some(*agent),
            Running::Command { .. } => None,
        }
    }
}

/// Kept flags, as pairs of flag and value or lone flags, each one this
/// agent keeps and each value safe.
fn valid_flags(agent: Agent, flags: &[String]) -> bool {
    let kept = agent.kept_flags();
    let mut words = flags.iter();
    while let Some(flag) = words.next() {
        let (name, inline) = match flag.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (flag.as_str(), None),
        };
        let Some(&(_, takes_value)) = kept.iter().find(|(f, _)| *f == name) else {
            return false;
        };
        let ok = match (takes_value, inline) {
            (true, Some(value)) => valid_value(value),
            (true, None) => words.next().is_some_and(|v| valid_value(v)),
            (false, None) => true,
            (false, Some(_)) => false,
        };
        if !ok {
            return false;
        }
    }
    true
}

/// Match credential shapes even inside quoted arguments or output.
fn credential_literal(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if lower.contains("-----begin ") && lower.contains("private key-----") {
        return true;
    }
    // GitHub's classic tokens: a prefix, then 36 letters and digits. The
    // length keeps names like `highs_count` from matching.
    if ["ghp_", "gho_", "ghs_", "ghu_", "ghr_"]
        .iter()
        .any(|prefix| {
            lower.match_indices(prefix).any(|(at, _)| {
                lower[at + prefix.len()..]
                    .bytes()
                    .take_while(u8::is_ascii_alphanumeric)
                    .count()
                    >= 30
            })
        })
    {
        return true;
    }
    if [
        "github_pat_",
        "glpat-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "xoxs-",
        "sk-proj-",
        "sk-ant-",
    ]
    .iter()
    .any(|prefix| lower.contains(prefix))
    {
        return true;
    }
    if text.as_bytes().windows(20).any(|w| {
        matches!(&w[..4], b"AKIA" | b"ASIA")
            && w[4..]
                .iter()
                .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
    }) {
        return true;
    }
    // An `sk-` key starts a word: `task-` or `disk-` followed by an id
    // isn't one.
    if lower.match_indices("sk-").any(|(at, _)| {
        lower[..at]
            .bytes()
            .next_back()
            .is_none_or(|b| !b.is_ascii_alphanumeric())
            && lower[at + 3..]
                .bytes()
                .take_while(u8::is_ascii_alphanumeric)
                .count()
                >= 16
    }) {
        return true;
    }
    lower.split_whitespace().any(|word| {
        word.split_once("://").is_some_and(|(_, rest)| {
            rest.split('/')
                .next()
                .is_some_and(|authority| authority.contains('@'))
        })
    })
}

fn secret_name(name: &str) -> bool {
    let name = name.trim_matches(['\'', '"']).to_ascii_lowercase();
    [
        "password",
        "passwd",
        "passphrase",
        "secret",
        "token",
        "api_key",
        "apikey",
        "access_key_id",
        "secret_access_key",
        "private_key",
    ]
    .iter()
    .any(|key| name == *key || name.strip_suffix(key).is_some_and(|s| s.ends_with('_')))
}

fn sensitive_arguments<'a>(words: impl Iterator<Item = &'a str>) -> bool {
    let mut words = words.peekable();
    let mut mysql = false;
    let mut curl = false;
    while let Some(word) = words.next() {
        let word = word.trim_matches(['\'', '"']);
        match base_name(word) {
            "mysql" | "mariadb" | "mysqldump" => mysql = true,
            "curl" => curl = true,
            _ => {}
        }
        if (mysql && word.starts_with("-p") && word.len() > 2)
            || (curl && word.starts_with("-u") && (word.len() > 2 || words.peek().is_some()))
        {
            return true;
        }
        let (name, value) = word
            .split_once('=')
            .map_or((word, None), |(name, v)| (name, Some(v)));
        if let Some(value) = value
            && !value.is_empty()
            && secret_name(name)
        {
            return true;
        }
        if !name.starts_with("--") && !name.contains(':') && !name.eq_ignore_ascii_case("bearer") {
            continue;
        }
        let has_value = value
            .or_else(|| words.peek().copied())
            .is_some_and(|v| !v.is_empty() && !v.starts_with("--"));
        if has_value
            && matches!(
                name.to_ascii_lowercase().as_str(),
                "--password"
                    | "--passwd"
                    | "--passphrase"
                    | "--secret"
                    | "--token"
                    | "--access-token"
                    | "--auth-token"
                    | "--api-token"
                    | "--api-key"
                    | "--api_key"
                    | "--apikey"
                    | "--client-secret"
                    | "--auth"
                    | "--credential"
                    | "--cookie"
                    | "cookie:"
                    | "authorization:"
                    | "bearer"
            )
        {
            return true;
        }
        if curl && name == "--user" && has_value {
            return true;
        }
        if let Some((key, val)) = word.split_once(':')
            && ((secret_name(key)
                && (!val.is_empty() || words.peek().is_some_and(|v| v.starts_with(['\'', '"']))))
                || matches!(
                    key.to_ascii_lowercase().as_str(),
                    "authorization" | "cookie"
                ))
            && (!val.is_empty() || words.peek().is_some())
        {
            return true;
        }
    }
    false
}

/// Split before removing quotes. A quoted semicolon in a SQL query is
/// data, while even a pipe without spaces starts a new command.
fn any_command(text: &str, check: impl Fn(&str) -> bool) -> bool {
    if !text.contains([';', '|', '&']) {
        return check(text);
    }
    let mut start = 0;
    let mut quote = None;
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                chars.next();
            }
            _ if quote == Some(c) => quote = None,
            _ if quote.is_some() => {}
            '\'' | '"' => quote = Some(c),
            // Shell redirections such as 2>&1 and &>file keep the same command.
            '&' if text[..i].ends_with(['>', '<']) || text[i + 1..].starts_with('>') => {}
            '|' if text[..i].ends_with('>') => {}
            ';' | '|' | '&' => {
                if check(&text[start..i]) {
                    return true;
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    check(&text[start..])
}

/// Ordinary output can contain unmatched punctuation. Keep scanning the
/// raw words even when the command can't be parsed by shlex.
pub fn sensitive(text: &str) -> bool {
    credential_literal(text)
        || any_command(text, |part| sensitive_arguments(part.split_whitespace()))
}

fn sensitive_command(line: &str) -> bool {
    sensitive(line)
        || any_command(line, |part| {
            shlex::split(part)
                .is_some_and(|words| sensitive_arguments(words.iter().map(String::as_str)))
        })
}

/// Printable text only, and not too long: what's typed at a prompt.
fn safe_line(line: &str) -> bool {
    !line.trim().is_empty() && line.len() <= MAX_LINE && !line.chars().any(char::is_control)
}

/// What the program `argv` is, as it would be typed again. `path` is the
/// process's `PATH`, to name a script the way it was typed. `exe` is the
/// program's own path, which tells a Claude Code started by its versioned
/// path apart.
pub fn classify(argv: &[OsString], exe: Option<&Path>, path: Option<&OsStr>) -> Option<Running> {
    let typed = typed_argv(argv, path);
    let words: Vec<&str> = typed
        .iter()
        .map(|word| word.to_str())
        .collect::<Option<_>>()?;
    let (&first, rest) = words.split_first()?;
    let first_name = base_name(first);

    let mut agent = Agent::from_name(first_name).map(|agent| (agent, rest));
    // Started by an interpreter, as npm and bun install them: `node
    // /opt/homebrew/lib/node_modules/@openai/codex/bin/codex.js`.
    if agent.is_none()
        && matches!(first_name, "node" | "nodejs" | "bun" | "deno")
        && let Some((&script, args)) = rest.split_first()
    {
        agent = Agent::from_name(base_name(script)).map(|agent| (agent, args));
    }
    // Claude Code's own installer names each version's binary by its
    // number, so started by its path it isn't called `claude`.
    if agent.is_none()
        && exe.is_some_and(|exe| {
            exe.parent()
                .is_some_and(|dir| dir.ends_with("claude/versions"))
                && first_name == exe.file_name().and_then(OsStr::to_str).unwrap_or_default()
        })
    {
        agent = Some((Agent::Claude, rest));
    }

    if let Some((agent, args)) = agent
        && let Some(running) = agent_session(agent, args)
    {
        return Some(running);
    }
    let line = shlex::try_join(words.iter().copied()).ok()?;
    (safe_line(&line) && !sensitive_command(&line)).then_some(Running::Command { line })
}

/// An agent's interactive session, from its arguments: the session id it
/// was given, if any, and flags to keep. `None` for one that isn't an
/// interactive session, such as `codex exec` or `claude --version`.
fn agent_session(agent: Agent, args: &[&str]) -> Option<Running> {
    // Asking for help or a version, or Claude printing one answer, isn't a
    // session to come back to.
    let one_off: &[&str] = match agent {
        Agent::Claude => &["-h", "--help", "-v", "--version", "-p", "--print"],
        Agent::Codex => &["-h", "--help", "-V", "--version"],
        Agent::OpenCode => &["-h", "--help", "-v", "--version"],
    };
    if args.iter().any(|a| one_off.contains(a)) {
        return None;
    }
    let mut args = args;
    let mut forks = false;
    let mut resume = false;
    if let Some(&first) = args.first()
        && !first.starts_with('-')
    {
        if agent == Agent::Codex && matches!(first, "resume" | "fork") {
            forks = first == "fork";
            resume = first == "resume";
            args = &args[1..];
        } else if agent.is_subcommand(first) {
            return None;
        }
    }
    let mut session = None;
    let mut flags = Vec::new();
    let kept = agent.kept_flags();
    let mut words = args.iter().peekable();
    let mut positional_seen = false;
    while let Some(&word) = words.next() {
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) if name.starts_with('-') => (name, Some(value)),
            _ => (word, None),
        };
        let mut value = || {
            inline
                .map(str::to_string)
                .or_else(|| words.peek().map(|v| v.to_string()))
        };
        let takes_session = match agent {
            Agent::Claude => matches!(name, "--resume" | "-r" | "--session-id"),
            Agent::OpenCode => matches!(name, "-s" | "--session"),
            Agent::Codex => false,
        };
        if takes_session {
            if let Some(id) = value().filter(|id| agent.valid_session(id)) {
                session = Some(id);
                if inline.is_none() {
                    words.next();
                }
            }
            continue;
        }
        if name == "--fork-session" {
            forks = true;
            continue;
        }
        if let Some(&(flag, takes_value)) = kept.iter().find(|(f, _)| *f == name) {
            if !takes_value {
                if inline.is_none() {
                    flags.push(flag.to_string());
                }
                continue;
            }
            if let Some(v) = value().filter(|v| valid_value(v)) {
                flags.push(flag.to_string());
                flags.push(v);
            }
            if inline.is_none() {
                words.next();
            }
            continue;
        }
        // Codex's session is the first word after `resume` that isn't a
        // flag or a flag's value.
        if agent == Agent::Codex && !word.starts_with('-') && !positional_seen {
            if !resume && matches!(word, "fork" | "resume") {
                forks |= word == "fork";
                resume = word == "resume";
                continue;
            }
            positional_seen = true;
            if resume && agent.valid_session(word) {
                session = Some(word.to_string());
            }
        }
        if agent == Agent::Codex
            && word.starts_with('-')
            && inline.is_none()
            && codex_takes_value(word)
        {
            words.next();
        }
    }
    // A forked session gets a new id, found from the agent's files.
    if forks {
        session = None;
    }
    Some(Running::Agent {
        agent,
        session,
        flags,
    })
}

/// Codex flags that take a value, so the value isn't taken for a session.
fn codex_takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-c" | "--config"
            | "-i"
            | "--image"
            | "-C"
            | "--cd"
            | "--add-dir"
            | "--enable"
            | "--disable"
            | "--remote"
            | "--remote-auth-token-env"
            | "--env"
            | "--local-provider"
    )
}

fn base_name(word: &str) -> &str {
    word.rsplit('/')
        .next()
        .unwrap_or(word)
        .trim_start_matches('-')
}

/// The arguments as typed. A script started through its `#!` line runs as
/// its interpreter with the script's path after it: `node
/// /opt/homebrew/bin/pnpm run dev` was typed `pnpm run dev`. It's named
/// back that way only when the file really starts with a `#!` line naming
/// that interpreter, and its name on `PATH` is that same file; otherwise
/// the path the shell passed (`./dev.sh`) is used.
fn typed_argv(argv: &[OsString], path: Option<&OsStr>) -> Vec<OsString> {
    let Some(interpreter) = argv.first().and_then(|a| a.to_str()) else {
        return argv.to_vec();
    };
    let interpreter = base_name(interpreter);
    // The interpreter's own flags come first (`#!/usr/bin/env -S node
    // --no-warnings`), and each must be in the `#!` line.
    for script_at in 1..argv.len().min(4) {
        let script = Path::new(&argv[script_at]);
        let Some(line) = shebang(script) else {
            if argv[script_at].to_str().is_some_and(|a| a.starts_with('-')) {
                continue;
            }
            break;
        };
        let words: Vec<&str> = line.split_whitespace().collect();
        let names_interpreter = words
            .iter()
            .any(|w| base_name(w) == interpreter || *w == interpreter);
        let flags_match = argv[1..script_at]
            .iter()
            .all(|flag| flag.to_str().is_some_and(|f| words.contains(&f)));
        if !names_interpreter || !flags_match {
            break;
        }
        let mut typed = Vec::with_capacity(argv.len() - script_at);
        let by_name = script
            .file_name()
            .filter(|name| find_on_path(name, path).is_some_and(|found| same_file(&found, script)));
        typed.push(by_name.map_or_else(|| argv[script_at].clone(), OsStr::to_os_string));
        typed.extend_from_slice(&argv[script_at + 1..]);
        return typed;
    }
    argv.to_vec()
}

/// The `#!` line of an executable file, if it has one.
fn shebang(path: &Path) -> Option<String> {
    if !path.is_absolute() && !path.starts_with(".") {
        return None;
    }
    let metadata = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        if metadata.permissions().mode() & 0o111 == 0 {
            return None;
        }
    }
    if !metadata.is_file() {
        return None;
    }
    let mut head = [0u8; 256];
    let mut file = fs::File::open(path).ok()?;
    let read = file.read(&mut head).ok()?;
    let head = &head[..read];
    let rest = head.strip_prefix(b"#!")?;
    let end = rest.iter().position(|&b| b == b'\n').unwrap_or(rest.len());
    std::str::from_utf8(&rest[..end]).ok().map(str::to_string)
}

/// Where `name` is on `path`, as a shell would find it.
fn find_on_path(name: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
    std::env::split_paths(path?)
        .map(|dir| dir.join(name))
        .find(|candidate| shebang(candidate).is_some())
}

fn same_file(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// ---------- Finding sessions in the agents' own files ----------

/// Where Claude Code keeps its settings and transcripts: `CLAUDE_CONFIG_DIR`
/// as the process had it, else `~/.claude`.
pub fn claude_home(config_dir: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    match config_dir {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => home.map(|home| Path::new(home).join(".claude")),
    }
}

/// Where Codex keeps its sessions: `CODEX_HOME`, else `~/.codex`.
pub fn codex_home(codex_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    match codex_home {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => home.map(|home| Path::new(home).join(".codex")),
    }
}

/// The folder Claude Code keeps a working folder's transcripts in:
/// `projects/` and the path with everything but letters and digits made a
/// dash. Very long names are cut and given a suffix by Claude, so those are
/// found by their start.
pub fn claude_project_dir(claude_home: &Path, cwd: &Path) -> Option<PathBuf> {
    const LONGEST: usize = 200;
    let name: String = cwd
        .to_string_lossy()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let projects = claude_home.join("projects");
    let exact = projects.join(&name);
    if exact.is_dir() || name.len() <= LONGEST {
        return Some(exact);
    }
    let start = &name[..LONGEST];
    fs::read_dir(&projects).ok()?.flatten().find_map(|entry| {
        let file_name = entry.file_name();
        file_name
            .to_str()
            .is_some_and(|n| n.starts_with(start))
            .then(|| entry.path())
    })
}

/// A session file, as last seen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transcript {
    pub id: String,
    pub size: u64,
    pub modified: SystemTime,
}

/// Claude Code's transcripts in `dir` written since `since`.
pub fn claude_transcripts(dir: &Path, since: SystemTime) -> Vec<Transcript> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let id = name.to_str()?.strip_suffix(".jsonl")?;
            if !is_uuid(id) {
                return None;
            }
            let metadata = entry.metadata().ok()?;
            let modified = metadata.modified().ok()?;
            (metadata.is_file() && modified + SLACK >= since).then(|| Transcript {
                id: id.to_string(),
                size: metadata.len(),
                modified,
            })
        })
        .collect()
}

/// Matches Claude Code's transcripts in one folder to the terminals running
/// Claude there. The process doesn't keep its transcript open, so the match
/// is made from timing: a file goes to a terminal when it's the only one
/// that grew while only that terminal printed. That follows `/clear` and
/// `/resume`, whose new or reopened file then grows. When it can't tell,
/// nothing is assigned, rather than a guess.
#[derive(Default)]
pub struct ClaudeFolder {
    sizes: HashMap<String, u64>,
    seen: bool,
}

/// One terminal running Claude in a folder, as [`ClaudeFolder`] sees it.
pub struct ClaudeTerminal<K> {
    pub key: K,
    pub started: SystemTime,
    /// Whether it printed anything since the last look.
    pub printed: bool,
    /// Whether it already has a session.
    pub known: bool,
}

impl ClaudeFolder {
    /// Takes in the transcripts as listed now, and returns the sessions
    /// that can be told apart: terminal and session id.
    pub fn observe<K: Clone>(
        &mut self,
        files: &[Transcript],
        terminals: &[ClaudeTerminal<K>],
    ) -> Vec<(K, String)> {
        let first_look = !self.seen;
        let grew: Vec<&Transcript> = files
            .iter()
            .filter(|f| match self.sizes.get(&f.id) {
                Some(&size) => f.size > size,
                None => !first_look,
            })
            .collect();
        self.sizes = files.iter().map(|f| (f.id.clone(), f.size)).collect();
        self.seen = true;

        let mut found = Vec::new();
        let printing: Vec<&ClaudeTerminal<K>> = terminals.iter().filter(|t| t.printed).collect();
        if let ([file], [terminal]) = (grew.as_slice(), printing.as_slice())
            && file.modified + SLACK >= terminal.started
        {
            found.push((terminal.key.clone(), file.id.clone()));
        } else if let [terminal] = terminals
            && !terminal.known
        {
            // One Claude in the folder, and one transcript written since it
            // started: that's its own, even before anything grew in step.
            let since: Vec<&Transcript> = files
                .iter()
                .filter(|f| f.modified + SLACK >= terminal.started)
                .collect();
            if let [file] = since.as_slice() {
                found.push((terminal.key.clone(), file.id.clone()));
            }
        }
        found
    }
}

/// The Codex session a process is in: the rollout file it has open, else
/// the only matching top-level rollout started in `cwd` after the process did. `open` is
/// every file the process and its children have open.
pub fn codex_session(
    codex_home: &Path,
    cwd: &Path,
    started: SystemTime,
    open: &[PathBuf],
    allow_fallback: bool,
) -> Option<String> {
    let sessions = codex_home.join("sessions");
    let canonical_sessions = sessions.canonicalize().unwrap_or_else(|_| sessions.clone());
    let mut owned = open
        .iter()
        .filter(|p| p.starts_with(&sessions) || p.starts_with(&canonical_sessions))
        .filter_map(|p| {
            let id = rollout_id(p)?;
            (!codex_meta(p).is_some_and(|m| m.has_parent)).then_some(id)
        });
    if let Some(id) = owned.next() {
        return owned.all(|other| other == id).then_some(id);
    }
    if !allow_fallback {
        return None;
    }

    // Rollouts sit in day folders, `sessions/2026/12/19`. Those from the
    // day before the process started (time zones) to the day after today.
    let mut days = HashSet::new();
    let tz = jiff::tz::TimeZone::system();
    let from = jiff::Timestamp::try_from(started).ok()?;
    let to = jiff::Timestamp::now();
    let mut at = from
        .checked_sub(jiff::SignedDuration::from_hours(24))
        .ok()?;
    let end = to.checked_add(jiff::SignedDuration::from_hours(24)).ok()?;
    while at <= end {
        for zone in [&tz, &jiff::tz::TimeZone::UTC] {
            days.insert(at.to_zoned(zone.clone()).strftime("%Y/%m/%d").to_string());
        }
        at = at.checked_add(jiff::SignedDuration::from_hours(12)).ok()?;
    }

    let mut best = None;
    for day in days {
        let Ok(entries) = fs::read_dir(sessions.join(day)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(id) = rollout_id(&path) else {
                continue;
            };
            let Some(modified) = entry.metadata().ok().and_then(|m| m.modified().ok()) else {
                continue;
            };
            if modified + SLACK < started {
                continue;
            }
            let Some(meta) = codex_meta(&path) else {
                continue;
            };
            if meta.cwd.as_deref() != Some(cwd) {
                continue;
            }
            if meta.started.is_some_and(|s| s + SLACK < started) {
                continue;
            }
            // A thread an agent started for itself has a parent; the
            // session typed into is the one without.
            if meta.has_parent {
                continue;
            }
            if best.is_some() {
                return None;
            }
            best = Some(id);
        }
    }
    best
}

/// The session id in a rollout's name: `rollout-2026-12-19T23-27-10-<uuid>.jsonl`.
fn rollout_id(path: &Path) -> Option<String> {
    let name = path.file_name()?.to_str()?;
    let stem = name.strip_prefix("rollout-")?.strip_suffix(".jsonl")?;
    let id = stem.get(stem.len().checked_sub(36)?..)?;
    is_uuid(id).then(|| id.to_string())
}

struct CodexMeta {
    cwd: Option<PathBuf>,
    started: Option<SystemTime>,
    has_parent: bool,
}

/// What a rollout's first line, its `session_meta`, says.
fn codex_meta(path: &Path) -> Option<CodexMeta> {
    let mut head = Vec::with_capacity(4096);
    fs::File::open(path)
        .ok()?
        .take(64 * 1024)
        .read_to_end(&mut head)
        .ok()?;
    let end = head.iter().position(|&b| b == b'\n').unwrap_or(head.len());
    let line: serde_json::Value = serde_json::from_slice(&head[..end]).ok()?;
    if line.get("type")?.as_str()? != "session_meta" {
        return None;
    }
    let payload = line.get("payload")?;
    let started = payload
        .get("timestamp")
        .and_then(|t| t.as_str())
        .and_then(|t| t.parse::<jiff::Timestamp>().ok())
        .map(SystemTime::from);
    Some(CodexMeta {
        cwd: payload
            .get("cwd")
            .and_then(|c| c.as_str())
            .map(PathBuf::from),
        started,
        has_parent: payload
            .get("parent_thread_id")
            .is_some_and(|p| !p.is_null()),
    })
}

/// The OpenCode session a process in `cwd` is in: the one in that folder
/// updated most recently since it started, as `opencode session list`
/// tells it. OpenCode keeps sessions in a database behind a service of its
/// own, so asking it is the only reliable way. This runs a program, so it
/// belongs on a background thread.
pub fn opencode_session(exe: &Path, cwd: &Path, started: SystemTime) -> Option<String> {
    let output = run_with_timeout(
        std::process::Command::new(exe)
            .args(["session", "list", "--format", "json"])
            .current_dir(cwd),
        Duration::from_secs(10),
    )?;
    opencode_pick(&output, cwd, started)
}

/// The session in `cwd` updated most recently since `started`, from
/// `opencode session list --format json`.
fn opencode_pick(json: &[u8], cwd: &Path, started: SystemTime) -> Option<String> {
    let since = started
        .checked_sub(SLACK)?
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()?
        .as_millis() as u64;
    let list: Vec<serde_json::Value> = serde_json::from_slice(json).ok()?;
    list.iter()
        .filter(|s| s.get("directory").and_then(|d| d.as_str()).map(Path::new) == Some(cwd))
        .filter_map(|s| {
            let id = s.get("id")?.as_str()?;
            let updated = s.get("updated")?.as_u64()?;
            (updated >= since && Agent::OpenCode.valid_session(id)).then_some((updated, id))
        })
        .max_by_key(|(updated, _)| *updated)
        .map(|(_, id)| id.to_string())
}

/// Runs `command`, returning what it printed if it succeeds in time. One
/// that takes too long is stopped.
fn run_with_timeout(command: &mut std::process::Command, limit: Duration) -> Option<Vec<u8>> {
    let output = crate::git::execute_bounded(command, None, limit, 16 * 1024 * 1024).ok()?;
    output.status.success().then_some(output.stdout)
}

#[cfg(test)]
#[path = "agents_tests.rs"]
mod tests;
