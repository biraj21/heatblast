# Heatblast notes

The goal, the plan, my progress, and things I want to refresh later.

Heatblast is a cross-platform desktop app for working on many Git worktrees at once, with a coding agent running in each.

## Goal

Editors like VS Code show one worktree at a time. I want to see all of them in one place, run agents in them in parallel, and review what they changed.

The app should let me:

- **Choose projects.** A project is a Git repo.
- **See every worktree** of every project in one list.
- **Share files across worktrees.** For each project I name files such as `.env`, and each new worktree gets them by symlink or copy.
- **Run several terminals per worktree**, mainly for coding agents.
- **Review code** by looking at each worktree's diff.
- **Open and edit files** in the app, with syntax colours, so a `.env` or a Python file doesn't need another editor.

It should stay bare bones. A terminal already solves most things, so the app is terminals, a small editor and the diff, each in its own tab.

## How I want to build it

- Built with Rust and [GPUI](https://gpui.rs/), both of which I'm learning through this project.
- I care more about system design and systems programming than about the code itself.
- I first planned to build it slowly, one slice a day. After Day 1 I changed my mind: an agent built the rest in one go, and I learn by reading and using it.

## Using it

```sh
cargo run --release                             # with Xcode's Metal Toolchain
cargo run --release --features runtime_shaders  # without it
cargo test                                      # all tests
scripts/bundle-macos.sh                         # target/release/Heatblast.app
scripts/install-macos.sh                        # build it into /Applications and open it
```

[release.md](release.md) covers signing and notarizing the app for other Macs.

1. Click **+** next to PROJECTS and pick a repo, or any worktree of one.
2. Hover a project's name: its **+** makes a new worktree and its gear opens its settings. There you list shared files such as `.env`, each one Link or Copy. You can also override the base branch there.
3. Click the project's **+** (or Cmd-N) and type a branch name. A new branch starts from the branch chosen under **Start from**, a dropdown of the project's branches, most recently committed first, that you can type to search (Tab reaches it). The base branch is chosen to begin with. An existing branch is checked out as it is. The folder goes in your home folder, at `~/heatblast/workspaces/<repo>/<branch>` (a taken name gets a number, such as `feat-2`); worktrees made before this stay where they are. Shared files are added and a terminal opens.
4. Run an agent in the terminal. The middle of the window is a row of tabs, as in VS Code or Zed: every terminal, open file and the diff is a tab. **+** at the end of the row opens another terminal. Click a tab to show it, drag it to reorder, and close it with **×** or a middle-click.
5. The sidebar on the right has two panels, **FILES** and **CHANGES**.
   - **CHANGES** is a tree of every file changed since the branch split from the base: commits, uncommitted edits and new files. As in VS Code, a folder holding only one folder shares its row (`src/components/forms`); click a folder to close or open it. Click a file to open the **Changes** tab, the whole diff, scrolled to that file. The diff runs in the tree's order.
   - **FILES** is the worktree's folder tree, with Git's status on each file and rolled up to folders. Click a file to open it in an editor tab, or drag it into a terminal to type its path.
6. In an editor tab, Cmd-S saves and Cmd-F finds. A dot on the tab means unsaved edits; closing it or quitting asks first. When an agent changes the file, an untouched tab reloads by itself. A tab you've typed in says so and lets you pick: the file on disk, or your version.
7. **Push** (the ↑ on the CHANGES panel) pushes the branch and sets its upstream. **Delete Worktree…**, in a worktree's ⋮ menu (on hover, or right-click the row), deletes its folder after you confirm; the branch and its commits stay. If there are uncommitted changes it asks a second time. The main worktree has no menu.

Both sidebars close (Cmd-B, Cmd-Alt-B, or the buttons in the header) and resize by dragging their edge. Which right panel was open is remembered.

Projects and sidebar layout are saved to `~/Library/Application Support/heatblast/config.json` on macOS, `~/.config/heatblast/config.json` on Linux, and `%APPDATA%\heatblast\config.json` on Windows. Set `HEATBLAST_CONFIG` to use another file.

The log goes to `~/Library/Logs/Heatblast/heatblast.log` on macOS, `~/.local/state/heatblast/heatblast.log` on Linux, and `%LOCALAPPDATA%\Heatblast\logs\heatblast.log` on Windows. It's moved to `heatblast.old.log` once past 5 MB. `HEATBLAST_LOG=debug` logs more, such as every failed Git command.

### Shortcuts

On macOS they use Cmd. On Linux and Windows they use Ctrl+Shift instead, so that Ctrl keys still reach the terminal; in an editor, Ctrl-S saves.

| Keys | Does |
|---|---|
| Cmd-O | Add a project |
| Cmd-N | New worktree in the current project |
| Cmd-T | New terminal tab |
| Cmd-W | Close the tab |
| Cmd-Shift-] / Cmd-Shift-[, Ctrl-Tab / Ctrl-Shift-Tab | Next / previous tab |
| Cmd-1 … Cmd-8, Cmd-9 | That tab; the last tab |
| Cmd-Alt-↓ / Cmd-Alt-↑ | Next / previous worktree (in an editor, a cursor below / above) |
| Cmd-Shift-G | The Changes panel and tab |
| Cmd-Shift-E | The Files panel |
| Cmd-R | Refresh from Git |
| Cmd-B / Cmd-Alt-B | Close or open the left / right sidebar |
| ↑ ↓ ← → Enter | Move, collapse, expand and open, in the file tree |
| Cmd-S / Cmd-F / Cmd-Z | Save / find / undo, in an editor |
| Cmd-] / Cmd-[ | Indent / outdent, in an editor |
| Cmd-C / Cmd-V / Cmd-K | Copy / paste / clear, in a terminal |
| Shift-PageUp / PageDown | Scroll a terminal's history |

Option works as Meta in the terminal, so Option-B and Option-F move by word. Option still types the ASCII characters a layout needs it for, such as `@` on a German Mac keyboard; AltGr does the same on Windows and Linux.

A program that turns on mouse reporting (vim with `mouse=a`, htop, tmux) gets clicks, drags and the wheel. Hold Shift to select text anyway.

### Status dots

| Dot | Means |
|---|---|
| Hollow | No terminals (terminal tabs only) |
| Grey | Terminals are open, and quiet (terminal tabs only) |
| Green | Working: output in the last two seconds |
| Yellow | Needs a look: a bell rang, or output arrived while you were looking at another worktree |

A worktree row shows a dot only when it's green or yellow; hover it for what it means. The number beside it is the count of changed files. Worktrees hang from a line under their project; the main one has a house after its name.

## Design

```
Project (repo path, shared files, base branch)   saved to config.json
 └─ Worktree                                     re-read from Git when its files change
     ├─ Session: tabs, diff, tree                keyed by folder path
     │   └─ Tab: a terminal, a file, or the diff
     └─ Diff                                     collected in the background, capped
```

- **Git is the source of truth.** The app runs `git worktree list --porcelain` instead of keeping its own list, so worktrees made by agents or by hand show up too.
- **A worktree is identified by its folder path.** This answers the Day 2 question. List positions break when the list changes, and branch names break on rename or detached HEAD. Paths come from Git's own list, because one folder can have several spellings (`/var` and `/private/var` on macOS).
- **Terminals outlive the view.** Sessions are stored by path, not inside what's drawn, so switching worktrees never stops an agent. Quitting stops them, after a warning if any are running a program.
- **Slow work stays off the UI thread.** Git runs in background tasks. Each terminal reads its PTY on its own thread, and the UI draws the latest state at most once a frame.
- **Shared files never get committed by accident.** Heatblast writes them into a marked block in `.git/info/exclude`, as `/path` without a trailing slash, so a symlinked folder is matched too. It never overwrites an existing file.
- **Destructive actions ask first.** That covers removing a worktree, removing anyway when it has changes, closing a terminal that's running a program, and quitting.
- **Diffs show everything since the branch split from the base:** `git diff $(git merge-base HEAD base)`, plus untracked files.
- **Refresh follows the file system, not a clock.** One `notify` watcher covers every worktree folder and the repo's Git folder. Changes are gathered until things are quiet for 200 ms, or for 1 s at most while an agent keeps writing. A path in an ignored folder (`target/`, `node_modules/`) costs nothing once its folder is known to be ignored. Then only the worktrees that changed are re-read, and a change in `.git` (a commit, a new worktree) re-reads the project. A poll every 30 s catches what watchers miss, such as network drives. Git jobs run at most 2–4 at a time (`refresh.rs`), so ten worktrees changing at once don't start forty `git` processes.
- **Asking Git what's ignored, fast and right.** `git check-ignore` is slow, because it checks the index for every path. Heatblast asks it with `--no-index`, which only matches rules, then asks `git ls-files` about the matches. A tracked file that a rule happens to match isn't ignored. About 15 times faster on 600 paths, with the same answers.
- **Huge diffs are capped, not slow.** Git's output is parsed as it streams. A file over 2,000 changed lines is collapsed until you click it, and only 100,000 lines are kept in total. New files over 1 MB aren't read. Rows for the diff and the file list are indices built in the background, and both lists draw only the rows on screen (`uniform_list`).
- **Word-level shading and syntax colours.** Edited lines are paired up and compared by words with `similar`, and only the words that changed are shaded. Lines that are too different stay whole. Colours come from tree-sitter running over the whole old and new files, not the diff's fragments, so a string or comment that starts outside a hunk is still coloured right. Old files come from `git cat-file --batch`, all in one process. Results are cached by blob id, so a reload only highlights what changed. The diff appears in plain text first, and colours follow when ready.
- **The file tree reads lazily.** A folder is read when it's opened, in the background. When the watcher reports a change, only that folder is re-read. Symlinks are shown with ↗ and never followed, so a link to `/` can't hang the tree.
- **Two copies of Heatblast don't lose each other's changes.** Each save takes a lock on `config.json.lock`, rereads the file, and merges: projects added, removed or changed by this copy since it last read the file are applied to what's there. Everything else stays as the other copy left it. Allowing only one copy was the alternative. Done kindly, that means handing off to the running copy over IPC, and running an installed copy beside `cargo run` is normal while building Heatblast.
- **Config files carry a version.** Files without one are version 0, which has the same shape as version 1. A file from a newer Heatblast is opened but never saved over, with a notice, so settings it added aren't lost.
- **Errors say what Git said.** Failed Git commands show Git's own message, and every error shown is also logged. Git older than 2.36, which lacks `worktree list -z`, or a missing Git, gets a notice at startup.
- **Panics abort, after logging.** The release build uses `panic = "abort"`: a panic is a bug, and unwinding would leave a PTY thread or the watcher dead behind a window that looks alive. The panic hook writes the message and a backtrace to the log first.
- **Tabs, not split panes.** Each worktree has its own row of tabs, so switching worktrees brings back what was open there. A tab is a terminal, a file or the diff (`Item` in `workspace.rs`); there is at most one diff tab, and a file opened twice shows its first tab. New tabs open after the shown one; closing the shown tab shows its right neighbour. Tabs are not restored after a restart, since a terminal's program can't be.
- **The right sidebar is two panels over one diff.** CHANGES and FILES are trees, drawn by the same row code (`file_tree::tree_row`) and sorted by the same key (`file_tree::SortKey`); both stay cheap because the diff behind them is collected only while it's on screen (the panel or the Changes tab is showing).
- **The editor is a library, not ours.** Writing an editor (undo, selections, wrapping, IME, search, big files) is a project of its own, and Zed's editor is GPL, which Heatblast can't use. `gpui-component`'s editor is Apache-2.0, built on the same GPUI 0.3 release, and has a rope, tree-sitter colours, undo, search and IME. Heatblast gives it the same grammars and colours as the diff, renames a few grammar captures to the names it knows (Markdown headings and links, escapes), and handles the files itself (`editor.rs`).
- **The editor never loses an edit, and never writes a half file.** Saving writes a temporary file beside the real one and renames it into place, so a crash leaves the old file or the new one, never a mix; permissions are kept. A path that's a link, such as a shared `.env`, is saved through the link, so it stays shared. Line endings and a byte-order mark are kept as the file had them. The watcher's events reload an untouched tab, keeping the cursor's line and scroll; a tab with edits is never overwritten, and saving over a newer file asks first. Binary files (a NUL byte in the first 8,000 bytes), files that aren't UTF-8, and files over 10 MB aren't opened; their tab offers the system's app instead.
- **File icons follow VS Code's Material Icon Theme exactly.** The icons and rules are imported from the published extension (`scripts/update-material-icons.py`), whose `material-icons.json` is the table VS Code itself uses, and embedded in the binary. A file is matched as VS Code does: its exact name first, ignoring case, then each extension from the longest, so `app.test.ts` tries `test.ts` before `ts`, and `.env` falls to the extension `env`. Folders match by name, with an open and a closed icon. The full set (1,136 icons, about 1.2 MB with the rules) is kept rather than a hand-picked few, so no file gets a different icon than in VS Code. Icons are decoded once and drawn at 16 points.
- **Every UI icon is Lucide.** Buttons, toggles, arrows and close marks were text characters from whatever font had them, so their sizes and weights didn't match. Now they're Lucide icons, copied from Lucide's own release by `scripts/update-lucide-icons.py` (only the 28 in use) and served by `icons::Assets`, Heatblast's asset source. They're served at `icons/<name>.svg`, the paths gpui-component's editor uses, so the editor's search bar and fold arrows draw too; before, the app had no asset source and those were blank. A test checks every path the editor asks for, using the library's own names, so a renamed icon fails a test instead of drawing nothing. GPUI tints an icon with its own colour, not its parent's, so an icon in a button follows the button's hover through a group.
- **Typed text and keys take different roads into a terminal.** Keys with their own bytes (Enter, arrows, Ctrl and Alt combinations) are encoded by `keys.rs` in the key handler. Text arrives through GPUI's input handler, the road the system's input methods use, so dead keys and Japanese or Chinese composition work. Text being composed is drawn at the cursor, underlined, and sent only once committed. One exception, on macOS only: a held key is sent straight away, because otherwise macOS offers its accent menu instead of repeating.
- **Mouse reports are a pure function** (`mouse.rs`) of the event and the modes the program set: X10, UTF-8 or SGR encoding; clicks, drags or all motion. Focus changes are reported too (`ESC [ I` and `ESC [ O`) when a program asks.
- **Box-drawing and block characters are drawn, not taken from the font** (`glyphs.rs`). Font glyphs leave gaps between rows and don't line up across cells, which breaks Claude Code's frames and logo. Lines are snapped to device pixels so neighbours meet. Double lines and diagonals are rare and are still left to the font.
- **Shells get a clean environment.** Started from another terminal or from inside Claude Code, Heatblast would pass on variables that mislead programs: `TERMINFO` pointing at another terminal's files, `CLAUDECODE` (which makes `claude` refuse to start) and Claude Code's session variables. `terminal/env.rs` lists what's removed and why; the shell is started through `/usr/bin/env -u …`, and on Windows they are removed from Heatblast's own environment at startup.

### Code map

| File | What's in it |
|---|---|
| `main.rs` | Startup, menus, shortcuts |
| `workspace.rs` | The window: state, tabs, panels, actions and drawing |
| `editor.rs` | An editor tab: loading, saving, following changes on disk, and the editor's colours |
| `git.rs` | Every `git` command |
| `watch.rs` | The file watcher, and sorting its events into worktrees and Git folders |
| `refresh.rs` | The queue that limits how many Git jobs run at once |
| `shared_files.rs` | Linking, copying, and the exclude block |
| `diff.rs` | Collecting and parsing diffs, word-level changes, syntax colours for a diff |
| `highlight.rs` | tree-sitter grammars and the colours for their captures, for the diff and the editor |
| `file_tree.rs` | The FILES panel, with Copy and Paste, and the row and sort order both trees use |
| `change_tree.rs` | The CHANGES tree: changed files under their folders, lone folders sharing a row |
| `truncated.rs` | Text cut off with an ellipsis that shows its whole self on hover, only when cut off |
| `paste.rs` | Copying pasted files and folders into a folder without overwriting anything |
| `icons.rs` | Lucide icons for the UI, and the asset source that serves them to GPUI and the editor |
| `file_icons/` | Material file and folder icons and the rules that pick them. `embedded.rs` is generated. |
| `config.rs` | Saved projects and layout, merged with other copies on save |
| `logging.rs` | The log file and the panic hook |
| `terminal/` | PTY, drawing the grid, keys, mouse reports, colours, box-drawing glyphs, the environment shells get |
| `text_input.rs` | The one-line inputs in dialogs: an `Editor` of plain text operations, and the view around it |
| `workspace_tests.rs` | Tests that drive the real UI, and the benchmarks |
| `repo_cases_tests.rs` | Unusual repositories: odd names, renames, symlinks, submodules |
| `paths.rs` | How a path is shown: in full, with home as `~`. Every label and message uses it; Clippy refuses `Path::display` elsewhere (`clippy.toml`) |
| `scripts/bundle-macos.sh`, `scripts/install-macos.sh`, `assets/macos/` | The `.app` bundle, its Info.plist and placeholder icon |
| `scripts/update-lucide-icons.py`, `assets/lucide/` | Copying the Lucide icons in use from a release; the icons and ISC licence |
| `scripts/update-material-icons.py`, `assets/material-icons/` | Importing Material Icon Theme from its published extension; the icons, rules and MIT licence |

## Stack

| Part | Choice | Why |
|---|---|---|
| UI | [`gpui`](https://crates.io/crates/gpui) 0.3 | The official release, published 9 December 2026. Older tutorials will be wrong in places. |
| Terminal | [`alacritty_terminal`](https://crates.io/crates/alacritty_terminal) 0.26 | Handles the shell process and escape codes. We draw the result. |
| Git | The `git` command | Existing hooks and logins keep working. |
| Editor | [`gpui-component`](https://crates.io/crates/gpui-component) 1.0, editor only | Apache-2.0; its `gpui-pre` feature is built on the same `gpui` 0.3.0. Zed's own editor is GPL. |

`gpui-component` is a whole component kit, and its setup function registers every component, so they all stay in the binary even though Heatblast draws only the editor. That costs about 9 MB.

Smaller crates, each doing one job that's easy to get subtly wrong:

| Crate | For |
|---|---|
| `notify` 9 | Watching worktrees for changes (Zed uses it too) |
| `similar` 3 | Word-level diffs of edited lines |
| `tree-sitter`, `tree-sitter-highlight` 0.27 and 11 grammar crates | Syntax colours, with each grammar's own highlight queries |
| `alphanumeric-sort` | Sorting `file2` before `file10` in the tree |
| `shlex` | Quoting a dropped file's path for the shell |
| `unicode-segmentation`, `unicode-width` | Cursor movement and cell widths in text fields and terminals |
| `log`, `jiff` | The log file and its timestamps. `jiff` was already built for GPUI. |
| `dirs` | Where config and logs go on each platform |
| `tempfile` | Saving a file: a temporary file beside it, renamed into place |

Bundled data:
- [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme) 5.41.0 (MIT): file and folder icons and their rules. To update, download the extension from Open VSX and run `scripts/update-material-icons.py`, as its header says.
- [Lucide](https://github.com/lucide-icons/lucide) 1.94.0 (ISC): the 28 icons in use, Heatblast's and the ones gpui-component draws, from its official release rather than gpui-component's copy, so the version and licence are upstream's and the UI doesn't depend on gpui-component. To update, or to add an icon, see `scripts/update-lucide-icons.py`.

To install the Metal Toolchain, run `xcodebuild -downloadComponent MetalToolchain`. macOS updates can remove it, as the 27.3 update did; reinstall it the same way. People who only run the finished app don't need it. [Shaders and `runtime_shaders`](#shaders-and-runtime_shaders) explains the difference.

## Testing

`cargo test` runs 116 tests. They cover the watcher and refresh queue, ignore rules against Git's own answers, capped and collapsed diffs, word shading, syntax colours, the file tree (lazy reading, statuses rolled up, keyboard), sidebars that close, resize and are remembered, two copies saving the same config, unusual repositories (names with spaces, newlines or bytes that aren't UTF-8, renames, mode changes, deletions, symlinks, submodules, a detached HEAD, a bare repo, locked worktrees and one deleted by hand), Git commands on real temp repos, diff parsing, shared files, config, key and mouse encoding, colours, glyph geometry, text editing, tabs (moving, closing, what's shown next), the editor's file handling (line endings, byte-order marks, links and permissions kept on save, binary and oversized files refused, the cursor kept across a reload, every grammar's renamed captures), and real login shells in a PTY: typed keys arrive once, composed text is sent only when committed, and a program that asks gets mouse and focus reports. Window-level tests drive the whole app with its real key bindings: add a project, share `.env`, create a worktree by typing its name, unshare `.env` and remove its link, run `pwd` in its terminal, review the diff, and remove the worktree. Another opens files from the tree and the CHANGES panel into tabs, types into an editor, follows an agent's edit, keeps typed edits when the file changes underneath, saves a shared `.env` through its link, and answers the unsaved-changes prompts on save, close and quit.

Ignored tests that need more than `cargo test` gives them:

- `cargo test screenshots -- --ignored` renders the real UI offscreen with Metal and saves PNGs to `target/screenshots/` (or `HEATBLAST_SCREENSHOTS`), so the UI can be checked without opening a window. It's the way to see the UI on this Mac: `screencapture` lacks Screen Recording permission here. Popups and tooltips appear on the app's clock, which only moves when the test advances it.
- `cargo test programs_ -- --ignored` runs real programs inside a terminal and saves screenshots to `target/screenshots/programs/`: Claude Code (typing, Shift+Enter, Esc, Ctrl-C, menus, paste, resize), vim (including `mouse=a` clicks), htop, and box drawing. `programs_claude_code` only types; it never sends a prompt.
- `cargo test --release programs_heavy_output -- --ignored --nocapture` measures output floods.
- `HEATBLAST_BENCH_REPO=<repo> cargo test --release bench_refresh -- --ignored --nocapture` times refreshing a repo with many worktrees.
- `HEATBLAST_BENCH_DIFF=<worktree> cargo test --release bench_huge_diff -- --ignored --nocapture` times collecting, showing, colouring and scrolling a big diff.

Cross-checking other platforms from a Mac (`cargo check` never links, so a C compiler for the target is all the native dependencies need):

```sh
# Linux: zig as the C compiler, fontconfig loaded at run time
CC_x86_64_unknown_linux_gnu=zcc CXX_x86_64_unknown_linux_gnu=zc++ \
AR_x86_64_unknown_linux_gnu="zig ar" RUST_FONTCONFIG_DLOPEN=1 \
  cargo clippy --target x86_64-unknown-linux-gnu --all-targets
# Windows: GPUI embeds a manifest with llvm-rc; tree-sitter's C needs headers
PATH="/opt/homebrew/opt/llvm/bin:$PATH" CC_x86_64_pc_windows_msvc=zcc-win \
AR_x86_64_pc_windows_msvc=llvm-ar \
  cargo clippy --target x86_64-pc-windows-msvc --all-targets
```

where `zcc` is a script running `zig cc -target x86_64-linux-gnu "$@"` without cc-rs's own `--target=` argument, and `zc++` the same with `zig c++`. `zcc-win` runs `zig cc -target x86_64-windows-gnu`, whose bundled MinGW headers are enough to compile the grammars for a check; nothing is linked.

## Speed

Measured on an M-series Mac with release builds. The refresh repo has 30,000 tracked files and 7 worktrees. The big diff has 6,002 changed files and 645,000 changed lines.

| What | Before | After |
|---|---|---|
| Idle cost of keeping statuses current | `load_project` every 4 s: 861 ms each, about 21% of a core | No Git runs until a file changes, plus a poll every 30 s |
| One worktree changes | Everything re-read: 861 ms | That worktree: 100–110 ms |
| All 7 worktrees change | 705 ms one by one | 376–401 ms, 4 at a time |
| Filtering 200 changed paths for ignored ones | 223 ms (`check-ignore`) | 29–31 ms |
| Collecting the big diff | 734 ms, 645,000 lines kept, 191 MB | 670 ms (Git itself takes 590 ms), 45,000 lines kept, 6–9 MB |
| Showing it | 481 MB more memory | 7–8 MB more; longest frame while loading 1 ms |
| Scrolling it | About 99 ms a frame | 1.3–1.4 ms median, 2–4 ms at p99 |
| Syntax colours, 300 Rust files | — | 60 ms in the background; 1 ms from the cache |

The terminal at 202×60, against the same command in a bare PTY:

| Flood | Heatblast | Bare PTY | Frame time, median / worst |
|---|---|---|---|
| `seq 1 10000000` | 14.1 s | 14.6 s | 0.50 / 2.5 ms |
| `cat` of 50 MB | 0.59 s | 0.48 s | 2.0 / 3.2 ms |
| Full-screen redraws for 5 s | 41,157 screens | 38,415 screens | 1.9 / 3.8 ms |
| `yes` for 5 s, then Ctrl-C | back at the prompt in 59–70 ms | | 1.55 / 3.1 ms |

Frames stay under 4 ms, so there's no cache of shaped rows: GPUI already caches the layout of repeated lines. The PTY thread never waits on the UI, and the UI holds the terminal's lock only while it reads the cells.

The release profile (fat LTO, one codegen unit, `panic = "abort"`) gave a 16.4 MB binary in 2 min 32 s, against 22.6 MB in 1 min 22 s with Cargo's defaults. With the editor it's 25.3 MB.

## Progress

- [x] **Day 1 (13 December 2026):** a window with a clickable sidebar, with made-up data.
- [x] **18 December 2026:** everything in the goal, built in one go: real worktrees, saved projects, creating and removing worktrees with shared files, a full terminal, several terminals per worktree, diffs, Push, status dots, shortcuts and tests.
- [x] **18 December 2026, later:** checked against real programs and finished the terminal: Claude Code, vim and htop run properly; composed input (IME and dead keys); mouse and focus reporting; drawn box characters; a clean environment for shells. Dialog text fields became real text fields. Unsharing a file offers to remove its links. Linux and Windows builds check cleanly with zero warnings.
- [x] **18 December 2026, production pass:** refresh driven by the file watcher; a capped, background-built diff that stays smooth at 645,000 lines; word-level shading and tree-sitter colours; a files sidebar; closable, resizable sidebars that are remembered; a versioned config that two running copies can share; a Git version check; a log file; tests against unusual repositories; a release profile and a macOS `.app`.
- [x] **18 December 2026, editor and tabs:** a tab for every terminal, file and the diff, instead of split panes; a CHANGES and a FILES panel on the right; an editor with syntax colours that saves safely, follows agents' changes and never drops your edits.
- [x] **18 December 2026, file icons:** Material Icon Theme's icons in the file tree, editor tabs and CHANGES list, matched the way VS Code matches them. An unsaved tab shows its dot where × goes, as in VS Code.
- [x] **18 December 2026, UI icons:** every button, toggle, arrow and close mark is a Lucide icon instead of a font character. The editor's search bar and fold arrows, blank until now, draw too.
- [x] **18 December 2026, sidebar and new worktrees:** each project's settings sit behind a gear on its header, shown on hover, instead of one button at the bottom for whichever project was selected. Worktrees show a branch icon, coloured as the status dot was. A new worktree can start from any branch, picked from a list of recent ones.
- [x] **18 December 2026, files and polish:** Copy and Paste in the file tree (Cmd-C, Cmd-V, or a right click), between worktrees and from Finder, never overwriting: a taken name gets " copy", as in Finder. The start branch is a searchable dropdown. Long names in CHANGES truncate instead of running into the counts, with the full path on hover. FILES is the first and default panel. The panel tabs are icons, as in VS Code's activity bar: files, and Git's compare icon, also on the Changes tab, with the number of changes beside it; the name and shortcut show on hover.
- [x] **18 December 2026, first week of daily use:** the sidebar drops the New worktree row for a **+** on the project's hover, beside its gear. Worktrees lose their branch icon, so their names line up, and hang from a guide line; the main one has a house after its name. A status dot shows only when a worktree is working or needs a look, with its meaning on hover. Changes use the branch icon. CHANGES is read again whenever it's shown, and whenever Git re-reads its worktree, so it's never stale after being hidden. A terminal whose program clears its title on exit gets its name back. CHANGES is a tree, as in Zed and VS Code, and the diff follows its order. A worktree name cut off by a narrow sidebar shows in full on hover, and only then.
- [ ] Use it daily, building Heatblast inside Heatblast.
- [ ] Run it on Linux and Windows. Both compile and lint cleanly, but neither has run yet.

## Known limits

- **Option can't type characters like `å` in a terminal**, because it's Meta there. ASCII characters a layout puts on Option still work. Dialog text fields take Option normally.
- **Double box lines and diagonals** (`═ ║ ╔ ╱`) come from the font, so they may show small gaps between rows. Single and heavy lines, rounded corners and blocks are drawn exactly.
- **Closing a terminal on Windows always asks**, because Heatblast can't yet tell there whether something other than the shell is running.
- **No Merge button, on purpose.** Merging is done in a terminal, or on the Git host.
- **Agents stop when the app quits, on purpose.**
- **Linux and Windows have only been compiled, not run.**
- **The app isn't signed or notarized**, so other Macs will refuse it until it is. [release.md](release.md) has the steps. The icon is a placeholder.
- **Syntax colours cover 12 languages:** Rust, TypeScript, TSX, JavaScript, Python, Go, JSON, TOML, YAML, Markdown, CSS and shell scripts. Other files, such as C or Swift, show plain text. Files over 1 MB aren't coloured.
- **Collapsed files show up to 50,000 lines when opened.** Past that, the diff says how many lines it left out.
- **Tabs aren't restored after a restart.**
- **The editor is a text editor**, with colours, undo and search, but no completion, go-to-definition or formatting. That's the agent's job and your own editor's.
- **Saving happens on the UI thread.** Files are 10 MB at most, so it's quick on a local disk, but a slow network drive would pause the window.
- **Watching needs file-system events.** On network drives, changes show up at the next 30 s poll, or on Cmd-R.

## Lessons learned

- **Read the platform code, not just the API.** Two Windows bugs were only visible in GPUI's Windows backend: it always posts the typed character, even for a key the app already handled, and it reports AltGr as Ctrl+Alt. Handling held keys or Ctrl+Alt in the key handler would have typed things twice.
- **The terminal's environment is inherited from wherever Heatblast started.** Launched from Ghostty, `TERMINFO` pointed at Ghostty's own folder and broke programs that looked up `xterm-256color`. Launched from Claude Code, nested `claude` refused to start or tied itself to the parent session.
- **Test with the real program.** Claude Code's frames looked broken only because font box characters leave gaps; unit tests of the escape-code handling would never have shown it. The offscreen screenshot harness made this cheap to see.
- **Most of the cost was in asking, not answering.** The old refresh ran every Git command for every worktree every 4 s, whether anything changed or not. Watching cut idle cost to nothing, and asking only about what changed cut the rest. Optimising the commands themselves would have saved far less.
- **Keep work proportional to what's on screen.** The big diff was slow because it built and laid out 645,000 rows to show 40. Capping what's kept and drawing only visible rows fixed both memory and frame time.
- **Read the tool's source for the fast path.** `check-ignore` was slow because of an index lookup per path that `--no-index` skips. The tracked-file check it gives up is cheap to redo with `ls-files` on just the matches.
- **An SVG's size is part of the drawing.** GPUI rasterises an SVG image at twice the size the file declares, and Material's icons declare anything from 4.5 to 1,024 units. Drawn as they were, small ones blurred and big ones took megabytes each. The import now gives every icon a 16×16 size, and a test checks each one renders at exactly 32×32 pixels.
- **A popup is clipped by any scrolling box it's drawn from.** GPUI draws a dropdown's menu last, on top, but keeps the clipping of where it was declared, so inside the dialog's scrolling box the branch list was cut off. Only the settings dialog scrolls now.
- **A headless test's clock stands still.** gpui-component's popups fade in over the app's clock, which in the screenshot test only moves when told to, so an open dropdown drew at opacity 0. The test advances the clock before its screenshot. The real app was never affected.
- **Ask the library the question it asks itself.** Whether text is cut off was first worked out from its shaped width, which counts kerning; GPUI's truncation counts each character's advance, so near the edge they disagreed. The label now asks GPUI's own line wrapper, for the room the text has rather than its box, which shrinks to fit.
- **One function per fact.** The New Worktree dialog built its folder from the same function that makes the folder, then shortened it its own way, to `…/app/feat`, which hid that it lives in `~/heatblast/workspaces`. Showing a path is now one function, and the lint makes a second way an error.
- **A library's icons need an asset source.** gpui-component's editor asks GPUI for `icons/…svg` files, and Heatblast had never served any, so its search bar drew empty buttons with no error. A screenshot of the open search bar showed it; a test of the paths it asks for keeps it fixed.
- **Measure what's actually measured.** The first flood numbers looked like a frame took 1.3 s. The test was running GPUI's whole task queue between frames; drawing alone takes under a millisecond.

## Things to refresh

### How a click reaches the screen

click → `select` changes the state → `cx.notify()` → GPUI calls `render` → new frame

- **State** is plain structs. `render` builds the whole UI from it.
- **`cx.notify()`** means "I changed, redraw me". Without it, the state changes but the screen may not.
- **`cx.listener`** gives a click handler access to the view. The handler runs long after `render` has finished, so it can't hold on to `self`.
- **`.id(...)`** is required before `.on_click`. IDs nest, so row 1 of one project doesn't clash with row 1 of another.

GPUI docs: [Entities](https://gpui.rs/docs/concepts/entities/), [Views and Elements](https://gpui.rs/docs/concepts/views-elements/)

### Rust so far

- **`&self` and `&mut self`:** the first can only read, the second can change things. Rust allows many readers or one writer, never both at once.
- **`Option<T>`:** a value or nothing. Rust has no null, and `match` makes you handle both cases.
- **Traits:** like interfaces. Their methods only work once the trait is imported, which is why we import `gpui::prelude::*`.
- **Closures:** inline functions, written `|args| { ... }`. `move` makes the closure own the values it uses.
- **Cargo features:** optional parts of a crate, turned on in `Cargo.toml`.

### Shaders and `runtime_shaders`

A **shader** is a small program that runs on the GPU. GPUI uses shaders to draw everything in the window, including rectangles, shadows and text. On macOS they are written in Apple's Metal language and, like Rust code, must be compiled before they can run.

`runtime_shaders` is a Cargo feature of `gpui_platform` that decides when that happens:

| | Feature on | Feature off (our default) |
|---|---|---|
| What goes into the app | Shader source code, as text | Compiled shaders |
| Who compiles it | macOS, when the app launches | The Metal Toolchain, during `cargo build` |
| Loading, first launch | About 350 ms | 0.1 ms |
| Loading, later launches | About 1 ms, because macOS caches the result | 0.1 ms |
| A broken shader shows up | When the app opens | When you build |

The times were measured on my Mac. Drawing speed should be the same either way, because the GPU runs the same shaders.

Heatblast has its own feature with the same name, which passes the choice on to GPUI:

```toml
[features]
runtime_shaders = ["gpui_platform/runtime_shaders"]
```

It is off unless you build with `--features runtime_shaders`.

**Why it isn't automatic:** Cargo can't turn a feature on because a tool is missing. A `build.rs` can inspect the machine, but Cargo picks every crate's features before any `build.rs` runs, so ours would be too late to change GPUI's. And code inside the app runs long after the choice was compiled in.

The same trade-off appears all over systems programming: do the work **ahead of time** for a faster start, or **just in time** for fewer build requirements.

GPUI docs: [macOS](https://gpui.rs/docs/platforms/macos/)
