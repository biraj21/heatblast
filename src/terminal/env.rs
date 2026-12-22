//! The environment programs see inside Heatblast's terminals.
//!
//! A child process inherits its parent's environment. Heatblast is often
//! started from another terminal, or from inside a coding agent, and some of
//! what it inherits describes that parent rather than Heatblast:
//!
//! - **Another terminal's identity.** Ghostty sets `TERMINFO` to a folder
//!   that holds only its own entry, so with `TERM=xterm-256color` programs
//!   such as `htop` can't find a terminal description at all. `TMUX` makes
//!   programs think they run inside tmux, and `COLORFGBG` tells them the
//!   other terminal's background colour.
//! - **A coding agent's session.** Claude Code gives the shells it starts
//!   variables such as `CLAUDE_CODE_SESSION_ID` and
//!   `CLAUDE_CODE_CHILD_SESSION`. A `claude` started with those behaves as
//!   part of that session.
//!
//!   Only when Heatblast itself was started from such a session: a
//!   `CLAUDE_CODE_*` setting the user made themselves (with `launchctl
//!   setenv`, say) is kept.
//! - **Another repository.** Started from a Git hook or alias, Heatblast
//!   inherits `GIT_DIR` and the like, which would point every shell's Git at
//!   that repository instead of the worktree it's in.
//! - **This repository's own Cargo settings**, when Heatblast is started
//!   with `cargo run`.
//!
//! These are dropped. The terminals run a login shell, which sets the user's
//! own variables again from their profile, so nothing the user chose is lost.

/// Variables set by other terminal programs and multiplexers.
const TERMINAL_PREFIXES: &[&str] = &[
    "ALACRITTY_",
    "GHOSTTY_",
    "ITERM_",
    "KITTY_",
    "KONSOLE_",
    "TMUX",
    "VSCODE_",
    "WEZTERM_",
    "WT_",
    "ZELLIJ",
];

const TERMINAL_NAMES: &[&str] = &[
    "COLORFGBG",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "STY",
    "TERMINAL_EMULATOR",
    "TERMINFO",
    "TERM_FEATURES",
    "TERM_SESSION_ID",
    "VTE_VERSION",
    "WINDOWID",
    // macOS sets this to the app that started the process, which some tools
    // read to tell which terminal they're in.
    "__CFBundleIdentifier",
];

/// Variables a parent Claude Code session gives the shells it starts.
const AGENT_PREFIXES: &[&str] = &["CLAUDE_CODE_"];
const AGENT_NAMES: &[&str] = &["CLAUDECODE", "CLAUDE_PID", "CLAUDE_EFFORT"];
/// Set in every shell Claude Code starts, so its presence says Heatblast was
/// started from one.
const AGENT_MARK: &str = "CLAUDECODE";

/// Set in `.cargo/config.toml` for `cargo test`, but Cargo gives it to
/// `cargo run` too. Passed on, it would hold the tests of every Rust project
/// in these terminals to two at a time.
const CARGO_NAMES: &[&str] = &["RUST_TEST_THREADS"];

/// `alacritty_terminal` sets these in every child for Alacritty's own use.
/// Heatblast isn't Alacritty, so they're removed too.
pub const SET_BY_ALACRITTY: &[&str] = &["ALACRITTY_WINDOW_ID", "WINDOWID"];

/// Which of `names`, the variables Heatblast inherited, should be removed
/// before starting a shell.
pub fn inherited_to_remove<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let names: Vec<String> = names
        .into_iter()
        .map(|name| name.as_ref().to_string())
        .collect();
    let in_agent = names.iter().any(|name| name == AGENT_MARK);
    let mut remove: Vec<String> = names
        .into_iter()
        .filter(|name| {
            let name = name.as_str();
            let agent = in_agent
                && (AGENT_NAMES.contains(&name)
                    || AGENT_PREFIXES.iter().any(|prefix| name.starts_with(prefix)));
            agent
                || TERMINAL_NAMES.contains(&name)
                || CARGO_NAMES.contains(&name)
                || crate::git::repository_variables().contains(&name)
                || TERMINAL_PREFIXES
                    .iter()
                    .any(|prefix| name.starts_with(prefix))
        })
        .collect();
    remove.sort();
    remove.dedup();
    remove
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn drops_other_terminals_and_agent_sessions_but_keeps_the_rest() {
        let inherited = [
            "PATH",
            "HOME",
            "LANG",
            "TERM",
            "TERM_PROGRAM",
            "TERMINFO",
            "TERMINFO_DIRS",
            "GHOSTTY_RESOURCES_DIR",
            "TMUX",
            "TMUX_PANE",
            "COLORFGBG",
            "CLAUDECODE",
            "CLAUDE_CODE_SESSION_ID",
            "CLAUDE_CODE_CHILD_SESSION",
            "CLAUDE_CONFIG_DIR",
            "ANTHROPIC_API_KEY",
            "SSH_AUTH_SOCK",
            "TERMINFO",
            "GIT_DIR",
            "GIT_AUTHOR_NAME",
            "RUST_TEST_THREADS",
        ];
        assert_eq!(
            inherited_to_remove(inherited),
            [
                "CLAUDECODE",
                "CLAUDE_CODE_CHILD_SESSION",
                "CLAUDE_CODE_SESSION_ID",
                "COLORFGBG",
                "GHOSTTY_RESOURCES_DIR",
                "GIT_DIR",
                "RUST_TEST_THREADS",
                "TERMINFO",
                "TMUX",
                "TMUX_PANE",
            ]
        );
    }

    #[test]
    fn keeps_the_users_own_agent_settings() {
        // Not started from Claude Code: a setting the user made stays.
        assert_eq!(
            inherited_to_remove(["PATH", "CLAUDE_CODE_USE_BEDROCK"]),
            Vec::<String>::new()
        );
    }
}
