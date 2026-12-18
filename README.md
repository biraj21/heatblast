# Heatblast

An agentic dev environment: one window for all your Git worktrees, with a coding agent running in each.

Editors like VS Code show one worktree at a time. Heatblast shows all of them in one place, runs agents in them in parallel, and lets you review what they changed.

## What it does

- **Projects and worktrees.** Add any Git repo; every worktree of every project shows up in one list, including ones made by agents or by hand.
- **Terminals, several per worktree,** mainly for coding agents. A status dot says which ones are working and which need a look. Switching worktrees never stops an agent.
- **Review.** Each worktree's diff since it split from the base branch, with syntax colours and word-level changes, plus its commit history.
- **A small editor,** with syntax colours, so a `.env` or a Python file doesn't need another app. It follows an agent's edits and never drops yours.
- **Shared files.** Name files such as `.env` once per project, and every new worktree gets them, by link or copy.

It stays bare bones on purpose. A terminal already solves most things, so the app is terminals, a small editor and the diff, each in its own tab.

## Not another Electron app

I didn't want another Electron slop. Heatblast is written in Rust on [GPUI](https://gpui.rs/), the GPU-drawn UI framework behind Zed. There's no browser inside it.

- Frames take under 4 ms, even while an agent floods a terminal.
- A diff of 645,000 changed lines scrolls at about 1.4 ms a frame, and showing it takes 7–8 MB more memory.
- Idle, it costs next to nothing: it watches the file system instead of asking Git every few seconds, with only a check every 30 s for what watchers miss.

## Running it

```sh
cargo run --release                             # with Xcode's Metal Toolchain
cargo run --release --features runtime_shaders  # without it
scripts/install-macos.sh                        # build Heatblast.app into /Applications
```

It runs on macOS. It also compiles cleanly for Linux and Windows, but hasn't been run there yet.

## More

[docs/notes.md](docs/notes.md) has the rest: how to use it, the shortcuts, the design decisions and why, the measurements, and lessons learned along the way.
