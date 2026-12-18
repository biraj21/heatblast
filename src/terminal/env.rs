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
    let mut remove: Vec<String> = names
        .into_iter()
        .map(|name| name.as_ref().to_string())
        .filter(|name| {
            let name = name.as_str();
            TERMINAL_NAMES.contains(&name)
                || AGENT_NAMES.contains(&name)
                || TERMINAL_PREFIXES
                    .iter()
                    .chain(AGENT_PREFIXES)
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
        ];
        assert_eq!(
            inherited_to_remove(inherited),
            [
                "CLAUDECODE",
                "CLAUDE_CODE_CHILD_SESSION",
                "CLAUDE_CODE_SESSION_ID",
                "COLORFGBG",
                "GHOSTTY_RESOURCES_DIR",
                "TERMINFO",
                "TMUX",
                "TMUX_PANE",
            ]
        );
    }
}
