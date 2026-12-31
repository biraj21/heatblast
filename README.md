<p align="center">
  <img src="assets/logo/heatblast-logo.png" alt="" width="128">
</p>

# Heatblast

[![Release](https://img.shields.io/github/v/release/biraj21/heatblast)](https://github.com/biraj21/heatblast/releases/latest)

A 🔥 dev environment for modern software engineering: one window for all your projects, Git worktrees and parallel coding agents.

Editors like VS Code show one worktree at a time. Heatblast shows all of them, runs agents in them in parallel, and lets you review what they changed.

![Heatblast: projects and worktrees on the left, Claude Code running in a terminal tab, and the Changes panel with a commit message on the right](docs/heatblast-ss.jpeg)

## What it does

- **Projects and worktrees.** Add any Git repo, or a folder of them all at once; every worktree of every project shows up in one list, whoever made it.
- **Terminals, several per worktree,** mainly for coding agents. A flame shows which agents are working, which are done and which need you. Switching worktrees never stops an agent.
- **Review.** Each worktree's diff against its base branch, with syntax colours and word-level changes, plus its commit history. Commit and push from the Changes panel, which counts the commits a push would send.
- **Search.** Find in Files across a worktree (Cmd-Shift-F), and find in a terminal's scrollback (Cmd-F).
- **A small editor** for a quick `.env` or Python edit. It follows an agent's edits and never drops yours. Images open in a viewer, and Cmd-Shift-V shows Markdown rendered.
- **`.worktreeinclude`.** New worktrees get a copy of the ignored files it names, such as `.env`, as in Claude Code and other tools. Folders such as a big cache can be symlinked instead.

It stays bare bones on purpose: terminals, a small editor and the diff, each in its own tab, with two side by side when you want to watch an agent and its changes.

## Install

On a Mac with Apple silicon and macOS 12 or later, [download Heatblast](https://github.com/biraj21/heatblast/releases/latest/download/Heatblast.dmg), open it and drag the app to Applications. It checks for new versions by itself, and shows a button when there's one. It isn't on Homebrew.

There's no download for [Linux and Windows](#linux-and-windows), only the source.

## Build it from source

A copy you build doesn't update itself.

### With a coding agent

Paste this to Claude Code, Codex or another agent:

```text
Install Heatblast on this Mac from https://github.com/biraj21/heatblast. Follow the "Instructions for agents" section of its README.
```

### By hand

You need [Rust](https://rustup.rs) 1.91 or newer and Apple's Command Line Tools (`xcode-select --install`). Then:

```sh
git clone https://github.com/biraj21/heatblast.git
cd heatblast
scripts/install-macos.sh
```

This builds `Heatblast.app`, puts it in `/Applications` and opens it. To update, run `git pull` and then the script again.

### Linux and Windows

Untested: the code is checked against both, but I've never built or run it there. If you'd like to try, you need Rust 1.91 or newer and what Zed's guide lists for [Linux](https://zed.dev/docs/development/linux) or [Windows](https://zed.dev/docs/development/windows), as both apps use GPUI. Then:

```sh
git clone https://github.com/biraj21/heatblast.git
cd heatblast
cargo run --release
```

[Open an issue](https://github.com/biraj21/heatblast/issues) to say how it went.

### Instructions for agents

1. Check that `xcode-select -p` and `cargo --version` work. If the first doesn't, run `xcode-select --install` and ask the user to finish it in the window that opens. If the second doesn't, ask before installing Rust from <https://rustup.rs>. If Rust is older than 1.91, run `rustup update stable`.
2. Clone `https://github.com/biraj21/heatblast.git` somewhere it can stay, as updates are built from it. If it's already cloned, run `git pull` there instead.
3. From that folder, run `scripts/install-macos.sh`. The first build takes a few minutes, so allow it at least 15.
4. It's done when the script prints `Installed Heatblast …` and `/Applications/Heatblast.app` exists.

- Use only this script to install. Heatblast isn't on Homebrew or crates.io, and `cargo build`, `cargo run` and `cargo install` make a bare program, not the app with its icon.
- The Metal Toolchain isn't needed. The script does without it.
- If it can't write to `/Applications`, run `mkdir -p ~/Applications && HEATBLAST_INSTALL_DIR=~/Applications scripts/install-macos.sh`.
- If Heatblast is already running, don't quit it: that stops the agents in its terminals. Tell the user to quit and open it again when they're ready.

## Not another Electron app

Heatblast is written in Rust on [GPUI](https://gpui.rs/), the GPU-drawn UI framework behind Zed. There's no browser inside it.

- Frames take under 4 ms, even while an agent floods a terminal.
- A diff of 645,000 changed lines scrolls at about 1.4 ms a frame and takes 7–8 MB more memory.
- Idle, it costs next to nothing: it watches the file system instead of polling Git, with a check every 30 s for what watchers miss.

## Development

```sh
cargo run --release                             # with Xcode's Metal Toolchain
cargo run --release --features runtime_shaders  # without it
```

These run Heatblast without installing it, so there's no app or icon.

## More

[docs/notes.md](docs/notes.md) has the rest: usage, shortcuts, design decisions, measurements, and lessons learned.

## Thanks

[wtclean](https://github.com/Ar9av/wtclean) by [Ar9av](https://github.com/Ar9av), for the way Heatblast tells that a branch was squash-merged and is safe to delete. If agents have left you a pile of old worktrees, try it.

## License

[MIT](LICENSE)
