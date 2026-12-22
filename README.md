<p align="center">
  <img src="assets/logo/heatblast-logo.png" alt="" width="128">
</p>

# Heatblast

A 🔥 agentic dev environment: one window for all your Git worktrees, with terminals running in each.

Editors like VS Code show one worktree at a time. Heatblast shows all of them, runs agents in them in parallel, and lets you review what they changed.

![Heatblast: projects and worktrees on the left, Claude Code running in a terminal tab, and the Changes panel with a commit message on the right](docs/heatblast-ss.png)

## What it does

- **Projects and worktrees.** Add any Git repo; every worktree of every project shows up in one list, whoever made it.
- **Terminals, several per worktree,** mainly for coding agents. A status dot shows which are working and which need a look. Switching worktrees never stops an agent.
- **Review.** Each worktree's diff against its base branch, with syntax colours and word-level changes, plus its commit history. Commit and push from the Changes panel, which counts the commits a push would send.
- **Search.** Find in Files across a worktree (Cmd-Shift-F), and find in a terminal's scrollback (Cmd-F).
- **A small editor** for a quick `.env` or Python edit. It follows an agent's edits and never drops yours. Images open in a viewer, and Cmd-Shift-V shows Markdown rendered.
- **`.worktreeinclude`.** New worktrees get a copy of the ignored files it names, such as `.env`, as in Claude Code and other tools. Folders such as a big cache can be symlinked instead.

It stays bare bones on purpose: terminals, a small editor and the diff, each in its own tab.

## Not another Electron app

Heatblast is written in Rust on [GPUI](https://gpui.rs/), the GPU-drawn UI framework behind Zed. There's no browser inside it.

- Frames take under 4 ms, even while an agent floods a terminal.
- A diff of 645,000 changed lines scrolls at about 1.4 ms a frame and takes 7–8 MB more memory.
- Idle, it costs next to nothing: it watches the file system instead of polling Git, with a check every 30 s for what watchers miss.

## Running it

```sh
cargo run --release                             # with Xcode's Metal Toolchain
cargo run --release --features runtime_shaders  # without it
scripts/install-macos.sh                        # build Heatblast.app into /Applications
```

It runs on macOS. It also compiles for Linux and Windows, but hasn't been run there yet.

## More

[docs/notes.md](docs/notes.md) has the rest: usage, shortcuts, design decisions, measurements, and lessons learned.

## Thanks

[wtclean](https://github.com/Ar9av/wtclean) by [Ar9av](https://github.com/Ar9av), for the way Heatblast tells that a branch was squash-merged and is safe to delete. If agents have left you a pile of old worktrees, try it.

## License

[MIT](LICENSE)
