# Heatblast notes

The goal, the plan, my progress, and things I want to refresh later.

Heatblast is a cross-platform desktop app for working on many Git worktrees at once, with a coding agent running in each.

## Goal

Editors like VS Code show one worktree at a time. I want to see all of them in one place, run agents in them in parallel, and review what they changed.

The app should let me:

- **Choose projects.** A project is a Git repo.
- **See every worktree** of every project in one list.
- **Give new worktrees their untracked files.** Each new worktree gets a copy of the ignored files the project's `.worktreeinclude` names, such as `.env`: the convention Claude Code, Conductor and others follow (it isn't part of Git). Files or folders that every worktree should share, such as a big cache, can be symlinked instead, set per project in Heatblast.
- **Run several terminals per worktree**, mainly for coding agents.
- **Review code** by looking at each worktree's diff.
- **Open and edit files** in the app, with syntax colours, so a `.env` or a Python file doesn't need another editor. Images open in a viewer, and Markdown and SVG files switch between their text and how they look.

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
2. Hover a project's name: its **+** makes a new worktree and its gear opens its settings. There you see the patterns in the project's `.worktreeinclude`, with a button to create or edit it, and list files to symlink. You can also override the base branch there.
3. Click the project's **+** (or Cmd-N) and type a branch name. A new branch starts from the branch chosen under **Start from**, a dropdown of the project's branches, most recently committed first, that you can type to search (Tab reaches it). The base branch is chosen to begin with. An existing branch is checked out as it is. The folder goes in your home folder, at `~/heatblast/workspaces/<repo>/<branch>` (a taken name gets a number, such as `feat-2`); worktrees made before this stay where they are. Linked files and the copies `.worktreeinclude` names are added, and a terminal opens.
4. Run an agent in the terminal. The middle of the window is a row of tabs, as in VS Code or Zed: every terminal, open file and diff is a tab. **+** at the end of the row opens another terminal. Click a tab to show it, drag it to reorder, and close it with **×** or a middle-click.
5. The sidebar on the right has three panels, **FILES**, **CHANGES** and **HISTORY**.
   - **CHANGES** starts with a box for the commit message, as in VS Code: it grows as you type, and **Commit** (or Cmd-Enter in the box) commits what's staged with it. Each worktree keeps its own message while you look elsewhere. A commit a hook refuses keeps the message, and the notice says why, with a button that copies the same commit as a command for a terminal (where a signing key can ask for its passphrase). Below it is one list, top to bottom, as in VS Code. **Merge Changes** lists files with conflicts, while there are any. **Staged Changes** and **Changes** are trees of what isn't committed: what's staged, and what's on disk but not staged, new files included. A file can be in both, with part of it staged. Last comes **Since main · 12 files**, a flat list of everything this worktree changed since the branch it was made from: commits and uncommitted edits. Each part folds away from its heading. Each file and folder has a checkbox at its right end, ticked when staged: tick it to stage, untick it to unstage (a folder's acts on the files in it). A heading's buttons, on hover, stage, unstage or discard the whole part. Right-click a row to open the file, stage or unstage, discard (after asking; a copy of what it overwrites goes to the Trash first, and a new file goes to the Trash), or Copy Path. Staging a conflicted file marks it resolved, and asks first if it still has `<<<<<<<` markers. Click a top row for the **Changes** tab, the staged diff then the unstaged one, where each file and each hunk has Stage, Unstage or Discard. Click a changed line to pick it, Shift-click to pick a range, and the hunk's buttons take only those lines (**Stage 2 Lines**); click a picked line again, or **Clear**, to let go. Discarding a hunk or lines asks first, and a copy of the file goes to the Trash; click a bottom row for the **Since main** tab, the whole review, scrolled to that file.
   - Each worktree is compared with the branch it was made from, which Heatblast records when it makes the worktree, such as `release/2.0`; the project's base branch is only for worktrees with no record.
   - **FILES** is the worktree's folder tree, with Git's status on each file and rolled up to folders. Click a file to open it in an editor tab; the keyboard stays in the tree, as in VS Code, so Enter or Cmd-Backspace still rename or delete it. Double-click to open it and start typing in it. Or drag it into a terminal to type its path. Right-click for **New File**, **New Folder**, Copy, Paste, **Rename** and **Move to Trash**; the two buttons at the top of the panel make a file or folder too. These are typed in the tree itself, as in VS Code: New File opens a name field at the top of the selected folder, or the selected file's folder, or the top if nothing is selected (click the empty space below the rows to select nothing). Only the name is typed; `drafts/idea.md` makes `drafts` there too. Rename turns the row's name into the field, with the name picked but not the extension, and open tabs follow. A name that's taken or uses `..` is said under the field as you type. Enter makes it, Esc gives up, and clicking elsewhere makes it too unless it's empty or wrong; switching to another app doesn't. Delete asks, then moves it to the Trash (the Recycle Bin on Windows), so it can be put back. Nothing is ever overwritten: a name that's taken is said under the field.
   - **HISTORY** lists the worktree's commits, newest first: the message, then the short hash, author and when. It shows 10; **Load 10 more** at the bottom adds the next 10, until the first commit. A commit, checkout or rebase updates it by itself.
6. **Go to File** (Cmd-P, or Ctrl-P on Linux and Windows) finds a file in the selected worktree by a few letters of its path, as in VS Code: `tmod` finds `src/terminal/mod.rs`. ↑ and ↓ pick, Enter opens it in a tab, Esc closes. Before you type, it lists the files the worktree changed first. **Find in Files** (Cmd-Shift-F, or the SEARCH panel beside HISTORY) looks for text in the worktree's files, the same files Go to File lists, so ignored ones such as `node_modules` aren't searched. Results are listed by file with their lines; click one to open the file with the match selected. The three buttons by the field match case, whole words, or a regular expression (Rust's `regex` syntax). **⋯** shows **files to include** and **files to exclude**, as in VS Code: globs separated by commas, such as `src, *.{ts,tsx}`. A pattern matches at any depth unless it starts with `./` or `/`, a folder's name takes in everything in it (ending in `/`, it names only a folder), commas in braces, in `[...]` or escaped with `\` don't separate, and exclude wins. Files over 4 MB, and ones that aren't UTF-8 text, are skipped, and the list stops at 2,000 lines. In a terminal, Cmd-F finds in its text and scrollback: Enter goes to the match above, Shift-Enter below, Esc closes. A program that has the whole screen (Claude Code's fullscreen mode, vim, less) keeps its own history and draws only what's shown, so only the screen can be searched, and the bar says so; for Claude Code it says to press Ctrl-O, then `/`, to search its own transcript.
7. In an editor tab, Cmd-S saves and Cmd-F finds. In a Markdown or SVG file, Cmd-Shift-V (as in VS Code and Zed), or the button above the text, shows it rendered, and again its text; images in Markdown are found beside the file, as on GitHub. Images from the web aren't fetched, and show as a placeholder: Heatblast makes no web requests, so opening a README can't call out to a tracking pixel. An image (PNG, JPEG, GIF, WebP, BMP, TIFF, ICO, up to 50 MB) opens in a viewer that fits it to the tab, says its size, and shows it anew when it changes on disk. A dot on the tab means unsaved edits; closing it or quitting asks first. When an agent changes the file, an untouched tab reloads by itself. A tab you've typed in says so and lets you pick: the file on disk, or your version.
8. **Push** (the ↑ on the CHANGES panel) pushes the branch and sets its upstream. Beside it is how many commits a push would send: the count ahead of the upstream, or for a branch that isn't on `origin` yet, "3 new", the commits on no branch of `origin`. Its tooltip says how many the upstream has that you don't. **Delete Worktree…**, in a worktree's ⋮ menu (on hover, or right-click the row), deletes its folder after you confirm; the branch and its commits stay. If there are uncommitted changes it asks a second time, before any terminal is stopped. The main worktree's menu has only the copy items.
9. A worktree removed outside the app (`git worktree remove` in a terminal) keeps its row, struck through, while it still has tabs open, so its terminals and unsaved files can be reached. **Close Its Tabs…** in its menu closes them, and the row goes with the last one.

Both sidebars close (Cmd-B, Cmd-Alt-B, or the buttons in the header) and resize by dragging their edge. Which right panel was open is remembered.

Projects and sidebar layout are saved to `~/Library/Application Support/heatblast/config.json` on macOS, `~/.config/heatblast/config.json` on Linux, and `%APPDATA%\heatblast\config.json` on Windows. Set `HEATBLAST_CONFIG` to use another file.

The log goes to `~/Library/Logs/Heatblast/heatblast.log` on macOS, `~/.local/state/heatblast/heatblast.log` on Linux, and `%LOCALAPPDATA%\Heatblast\logs\heatblast.log` on Windows. It's moved to `heatblast.old.log` once past 5 MB. `HEATBLAST_LOG=debug` logs more, such as every failed Git command.

### Shortcuts

On macOS they use Cmd. On Linux and Windows they use Ctrl+Shift instead, so that Ctrl keys still reach the terminal; in an editor, Ctrl-S saves.

| Keys | Does |
|---|---|
| Cmd-O | Add a project |
| Cmd-N | New worktree in the current project |
| Cmd-T or Ctrl-Shift-` | New terminal tab (the second as in VS Code and Zed) |
| Cmd-Enter (in the message box) | Commit what's staged |
| Cmd-W | Close the tab |
| Cmd-Shift-] / Cmd-Shift-[, Ctrl-Tab / Ctrl-Shift-Tab | Next / previous tab |
| Cmd-1 … Cmd-8, Cmd-9 | That tab; the last tab |
| Cmd-Alt-↓ / Cmd-Alt-↑ | Next / previous worktree (in an editor, a cursor below / above) |
| Cmd-H / Cmd-Alt-H / Cmd-M | Hide Heatblast / hide the others / minimize (macOS) |
| Cmd-Shift-G | The Changes panel and tab |
| Cmd-Shift-E | The Files panel |
| Cmd-P | Go to File in the selected worktree (also plain Ctrl-P on Linux and Windows, except in a terminal) |
| Cmd-Shift-F | Find in Files in the selected worktree (on Linux and Windows, from outside a terminal) |
| Cmd-R | Refresh from Git |
| Cmd-B / Cmd-Alt-B | Close or open the left / right sidebar |
| ↑ ↓ ← → Cmd-↓ | Move, collapse, expand and open, in the file tree (Enter opens on Linux and Windows) |
| Enter or F2 / Cmd-Backspace | Rename / move to the Trash, in the file tree, as in Finder (F2 and Delete on Linux and Windows) |
| Cmd-S / Cmd-F / Cmd-Z | Save / find / undo, in an editor |
| Cmd-Shift-V | Markdown or SVG: rendered view / text, as in VS Code and Zed |
| Cmd-] / Cmd-[ | Indent / outdent, in an editor |
| Cmd-C / Cmd-V / Cmd-K | Copy / paste / clear, in a terminal. Cmd-K sends `^L` only at a prompt, so a running program never gets it as a key |
| Shift-PageUp / PageDown | Scroll a terminal's history |
| Cmd-F | Find in a terminal; Enter / Shift-Enter for the match above / below (Ctrl-Shift-F on Linux and Windows) |

On macOS the menu bar has the usual Edit menu (Undo, Redo, Cut, Copy, Paste, Select All) and Window menu, so Cmd-C and Cmd-V also work in the system's own panels, such as Add Project's.

Option works as Meta in the terminal, so Option-B and Option-F move by word. Option still types the ASCII characters a layout needs it for, such as `@` on a German Mac keyboard; AltGr does the same on Windows and Linux.

A program that turns on mouse reporting (vim with `mouse=a`, htop, tmux) gets clicks, drags and the wheel. Hold Shift to select text anyway.

### Status dots

| Dot | Means |
|---|---|
| Hollow | No terminals (terminal tabs only) |
| Grey | Terminals are open, and quiet (terminal tabs only) |
| Green | Working: output in the last two seconds |
| Yellow | Needs a look: a bell rang, or output arrived while you were looking at another worktree |

Under a worktree's name, in smaller text, a second line says what it holds, such as "2 terminals · 5 changes", leaving out what there's none of; a worktree with neither has no second line. The line starts with a dot only when the worktree is green or yellow; hover it for what it means. Worktrees hang from a line under their project; the main one has a house after its name.

The header above the tabs names the project before the worktree, as in `backend / feat-login`, since worktrees of different projects often share a branch name.

## Design

```
Project (repo path, linked files, base branch)   saved to config.json
 └─ Worktree                                     re-read from Git when its files change
     ├─ Session: tabs, diff, tree                keyed by folder path
     │   └─ Tab: a terminal, a file, or the diff
     └─ Diff                                     collected in the background, capped
```

- **Git is the source of truth.** The app runs `git worktree list --porcelain` instead of keeping its own list, so worktrees made by agents or by hand show up too.
- **A worktree is identified by its folder path.** This answers the Day 2 question. List positions break when the list changes, and branch names break on rename or detached HEAD. Paths come from Git's own list, because one folder can have several spellings (`/var` and `/private/var` on macOS).
- **Terminals outlive the view.** Sessions are stored by path, not inside what's drawn, so switching worktrees never stops an agent. Quitting stops them, after a warning if any are running a program or a file has unsaved edits. A program counts as running when it's in the foreground, or is a background job (`npm run dev &`) still printing to the terminal; a prompt hook's quick `git` call or a helper that writes elsewhere doesn't. Every way of quitting asks: Cmd-Q and the menu, even with the window minimized, the Dock, logging out. The Dock and logging out reach the app only through macOS's `applicationShouldTerminate:`, which GPUI doesn't offer, so `quit.rs` adds it to GPUI's app delegate and answers "not yet" until the prompt has been answered.
- **Slow work stays off the UI thread.** Git runs in background tasks. A new terminal's shell starts in one, with its history set up there, as restored ones do, so its tab appears a moment after it's asked for. Each terminal reads its PTY on its own thread, and the UI draws the latest state at most once a frame.
- **Copies follow `.worktreeinclude`, and only of what Git ignores.** `git ls-files --others --ignored --directory --exclude-from=.worktreeinclude` lists what it names in the main worktree; a file is copied only if Git ignores it there and in the new worktree (a folder is asked about as `name/`, since it isn't in the new worktree yet), and never over something already there.
- **Linked files stay excluded from Git.** Heatblast writes an anchored rule for each configured path in its `.git/info/exclude` block. It locks the repository while reading saved settings, updating that block and sharing files. Before removing a retired rule, it checks the worktrees Git currently lists and keeps the rule if a copy or link remains. Each destination must pass Git’s effective-ignore check before a copy or link is created. An unreadable exclude file is preserved.
- **New, Rename and Delete never replace anything, and Delete can be undone** (`file_ops.rs`). What's typed is a name in its folder, checked before anything is touched: no `..`, no absolute path, nothing in `.git`. A new file is made with `create_new` and a new folder with `create_dir`, both of which fail if the name exists, rather than checking first. A rename goes through `copy.rs`'s exclusive rename, so another program taking the name meanwhile makes it fail rather than be overwritten; a rename that only changes case (`readme.md` to `README.md`) is told apart by the file's identity, since a disk that ignores case says that name is taken. Delete moves to the Trash with the `trash` crate, through macOS's own `NSFileManager` call rather than Finder, which would need permission to control Finder. Its tests delete for good, so running them never fills your Trash; one ignored test tries the real Trash. Names are typed in the tree, not in a dialog: a dialog put the folder in the text, where it could be changed by accident, and took the eyes away from where the file goes. The tree owns the field and checks it against the folder's listing as it's typed; the workspace does the work, moves tabs, and answers back, and the tree then shows the result selected, reading the folders now rather than waiting for the watcher. Clicking away makes it, as in VS Code, but GPUI also says focus left when the window stops being active, so that's ignored: the field still has focus on coming back. Tabs of a renamed file, or of files in a renamed folder, take the new path and its language's colours; a deleted file's tab closes unless it holds edits, which stay with the usual "deleted, saving puts it back" banner.
- **Copies never overwrite, and never leave pieces.** Copies from `.worktreeinclude` and Paste both go through `copy.rs`: the copy is built in a private staging folder on the target volume, then renamed into place with `renamex_np(RENAME_EXCL)` (macOS), `renameat2(RENAME_NOREPLACE)` (Linux) or `MoveFileExW` without replace (Windows), which fails if the name was taken meanwhile. Checking first and copying after left a gap another program could use. A disk without such a rename (exFAT, SMB, NFS) still never loses what's at the name: a file gets the new name as a hard link and then drops the old one; a folder, a link, or a file where hard links aren't allowed first claims the name with an empty placeholder that only it may replace. Staging goes in the Git folder when that's on the same volume. Otherwise (a worktree on another disk from its repository, or a Git folder inside the checkout) it goes beside the target, once rules in `info/exclude` for `.heatblast-copy-*/`, `.heatblast-save-*/` and `.heatblast-recovery-*/` make Git ignore it. Nothing is staged where Git would still see it. On APFS `fs::copy` clones a file, but only to a name that doesn't exist yet, which is why the target isn't claimed first; a 1 GB file pastes in under a millisecond and takes no space. Folders keep their permissions, so a `0700` secrets folder stays `0700`. Links inside a folder stay links; a shared file that's itself a link is copied as the file it points to. Link mode falls back to a copy where links aren't allowed.
- **Destructive actions ask first.** That covers removing a worktree, removing anyway when it has changes, closing a terminal that's running a program, and quitting. Removing a project or a worktree names the files with unsaved edits it would drop.
- **Dialogs own the keyboard.** While one is open, only Quit, Minimize and Zoom reach the window; Cmd-W can't close the tab behind it. Each dialog has a number, so work it started (loading branches, making a worktree) only updates that dialog, not one opened after it was closed; a worktree that finishes after its dialog closed says it's ready instead.
- **Diffs show everything since the branch split from the base:** `git diff $(git merge-base HEAD base)`, plus untracked files, plus files staged with a change that was then undone on disk (`S`), which a net diff would hide. A base that doesn't exist is said so above the diff, rather than quietly comparing with HEAD. Status, the count and the diff share one comparison and one list of files, so they can't disagree. `git diff` against the working tree writes the index back, holding `index.lock`, whenever a file was touched without changing; an agent's `git commit` at that moment would fail. Heatblast gives each diff a private copy of the index (a clone on APFS) instead. Every Git command has a time limit, 2 minutes or 15 for a push, and is stopped with its whole process group, so one hung `git` can't stop refreshing for good. Variables such as `GIT_DIR` inherited from wherever Heatblast started are removed, so commands reach the repository asked for.
- **Refresh follows the file system, not a clock.** One `notify` watcher covers every worktree folder and the repo's Git folder. Changes are gathered until things are quiet for 200 ms, or for 1 s at most while an agent keeps writing. A path in an ignored folder (`target/`, `node_modules/`) costs nothing once its folder is known to be ignored. Then only the worktrees that changed are re-read, and a change in `.git` (a commit, a new worktree) re-reads the project. A poll every 30 s catches what watchers miss, such as network drives, and re-reads open file trees when there's no watcher. Repositories using reftable (Git 3's default) are watched through `reftable/`. Changing a `.gitignore` forgets what's known to be ignored, and a Git job that started before that can't put it back. Git jobs run at most 2–4 at a time (`refresh.rs`), so ten worktrees changing at once don't start forty `git` processes.
- **Asking Git what's ignored, fast and right.** `git check-ignore` is slow, because it checks the index for every path. Heatblast asks it with `--no-index`, which only matches rules, then asks `git ls-files` about the matches. A tracked file that a rule happens to match isn't ignored. About 15 times faster on 600 paths, with the same answers.
- **Huge diffs are capped, not slow.** Git's output is parsed as it streams. A file over 2,000 changed lines is collapsed until you click it, and only 100,000 lines are kept in total. New files over 1 MB aren't read. Rows for the diff and the file list are indices built in the background, and both lists draw only the rows on screen (`uniform_list`). Long lines are kept to a bounded length and the diff scrolls sideways to its widest row. A reload keeps the line being read in place, by file and row, so lines added above don't push it down.
- **Word-level shading and syntax colours.** Edited lines are paired up and compared by words with `similar`, and only the words that changed are shaded. Lines that are too different stay whole. Colours come from tree-sitter running over the whole old and new files, not the diff's fragments, so a string or comment that starts outside a hunk is still coloured right. Old files come from `git cat-file --batch`, all in one process. Results are cached by blob id, so a reload only highlights what changed. The diff appears in plain text first, and colours follow when ready. One colouring job runs per worktree; one asked for meanwhile runs after it, on the newest diff, so agents writing fast can't pile up jobs that each start from an empty cache. The diff and the editor map grammar captures to colours from one table (`highlight::CAPTURES`).
- **The file tree reads lazily.** A folder is read when it's opened, in the background, at most four at a time. When the watcher reports a change, only that folder is re-read; a reload of everything (a commit, a new ignore rule) reads the folders on screen and marks the rest stale, to read when they're opened. Symlinks are shown with ↗ and never followed, so a link to `/` can't hang the tree; a link shows its Git status as a file, as Git tracks it.
- **Two copies of Heatblast don't lose each other's changes.** Each save takes a lock on `config.json.lock`, rereads the file, and merges: projects added, removed or changed by this copy since it last read the file are applied to what's there. Everything else stays as the other copy left it, and projects the other copy added or removed show up here too; one with tabs open here stays. Saving runs in the background, one save at a time. Allowing only one copy was the alternative. Done kindly, that means handing off to the running copy over IPC, and running an installed copy beside `cargo run` is normal while building Heatblast.
- **Config files carry a version.** Files without one are version 0, which has the same shape as version 1. A file from a newer Heatblast is opened but never saved over, with a notice, so settings it added aren't lost.
- **Errors say what Git said.** Failed Git commands show Git's own message, and every error shown is also logged. Git older than 2.36, which lacks `worktree list -z`, or a missing Git, gets a notice at startup.
- **Panics abort, after logging.** The release build uses `panic = "abort"`: a panic is a bug, and unwinding would leave a PTY thread or the watcher dead behind a window that looks alive. The panic hook writes the message and a backtrace to the log first.
- **Only the window in front looks focused** (`focus.rs`). A window keeps its focused view while another window or app is in front, so focus alone would draw a solid terminal cursor, a field's caret and the file tree's focused row in a window keys don't reach, and typing would go elsewhere. `focus::has_keyboard` asks for both, the window being active and the view having focus, and the terminal's cursor goes hollow otherwise, as in Terminal and Ghostty. The code editor's caret already behaves this way in gpui-component. Checks that decide where keys go, rather than how things look, still ask for focus alone.
- **Tabs, not split panes.** Each worktree has its own row of tabs, so switching worktrees brings back what was open there. A tab is a terminal, a file, the Changes tab or the Since tab (`Item` in `workspace.rs`); there is at most one of each of the last two, and a file opened twice shows its first tab. New tabs open after the shown one; closing the shown tab shows its right neighbour. Terminal tabs come back after a restart (below); files and the diff don't.
- **Terminals come back after a restart, and nothing runs by itself** (`workspace_restore.rs`, `saved_terminals.rs`, `terminal/snapshot.rs`). Every 30 s, and at quit, each worktree's terminals are saved to `terminals/<hash>.json` beside `config.json`: their order, which was shown, each shell's folder (asked of the OS, so `cd` counts) and its last 200 lines with their colours, written by our own small serializer since alacritty_terminal can't save its contents. While a full-screen program is open, the main screen from before it is saved instead. The first time a worktree is selected, its shells start again in those folders with those lines above a `[Restored · …]` line. Saved text is checked on the way back in: anything but printable text, line breaks and colour codes drops the line, so a file can't make the terminal answer a query into the shell. A copy of Heatblast writes a worktree's file only once it restored it or opened a terminal there, so a worktree not visited keeps its file; files go when every terminal closes, when the worktree or project is deleted in the app, or once its project has loaded and the folder is really gone. Folder 0700, files 0600, written atomically, and a slow save never overwrites a newer one.
- **Each terminal has its own shell history** (`terminal/shell_history.rs`). A shell keeps one history file for every window and reads it at start, so every terminal's Up showed whatever shell exited last, from any worktree. Each terminal now has an id, saved with it, and its history goes in `shell-history/<id>` beside `config.json` (folder 0700). zsh reads its history only once all its startup files have run, and `/etc/zshrc` on macOS sets `HISTFILE` after anything a parent sets, so `ZDOTDIR` points at four startup files of Heatblast's own (`.zshenv`, `.zprofile`, `.zshrc`, `.zlogin`). Each runs the user's file of the same name at the top level, with the user's `ZDOTDIR` (followed if their `.zshenv` moves it); the last one zsh reads puts `ZDOTDIR` back and sets `HISTFILE` to the terminal's file, with `inc_append_history` unless the user chose `share_history` or `inc_append_history_time`. No hook is involved, so a `.zshrc` that replaces `precmd_functions` changes nothing, and a user who turned history off (no `HISTFILE`, one that isn't a file such as `/dev/null`, or `SAVEHIST` 0) keeps it off. The startup files are checked as each shell starts, in the background, and only a regular file of the right size is read, opened so it can't block, and anything else at the name (a link, a pipe) is replaced. Bash gets `HISTFILE` in its environment; other shells keep their usual history, as does a terminal whose history folder can't be used, which still opens. A restored terminal gets its history back, a new one starts empty, and the user's own `~/.zsh_history` isn't read or written. An open terminal holds an `flock` on `<id>.claim` (not `.lock`: zsh locks with `<file>.LOCK`, the same name on a case-insensitive disk, and then never writes), so a second copy of Heatblast restoring the same saved terminal goes on from a copy under a new id. A lock counts only if the file locked is still the one at the path, since cleanup deletes claim files while holding them. At launch, once every terminal save has read, histories that no saved or open terminal names, none holds, and that weren't written in the last week are deleted; a save that can't be read keeps them all. The week is for a terminal whose first save failed or was cut short by a crash: it isn't restored, but what its shell wrote can still be found in the folder. A new terminal is saved as soon as its tab appears, and a restore is saved as soon as it ends (when a terminal may have got a new id), not at the next 30 s tick, so after a crash the terminal comes back with its history.
- **What was running is typed back, not run** (`agents.rs`, `terminal/foreground.rs`). Heatblast reads each terminal's foreground process from the OS (argv, start time, folder, a few environment variables), so it knows `pnpm run dev` or `claude --model opus` is running there. A plain program comes back as its command line, quoted again with `shlex`. A coding agent comes back as its resume command, `claude --resume <id>`, `codex resume <id>` or `opencode -s <id>`, with only the flags that matter kept (model, permission mode), never the original command, which would start a new session. An agent started with its sessions moved, as an alias for a second account does (`CLAUDE_CONFIG_DIR=~/.claude-mine claude`, or `CODEX_HOME`), comes back with that variable, `env CLAUDE_CONFIG_DIR=/Users/me/.claude-mine claude --resume <id>`: the alias is the shell's and never reaches the program, so the variable it set is what can be seen, and it's what the alias runs. It goes through `env` because an alias or function named `claude` could set the variable again over an assignment typed in front, and as an absolute path, a relative one taken from the agent's folder as Codex takes it, so neither the restored shell's `$HOME` nor its folder matters. An agent started by its path, as an alias can do for one that isn't on `PATH`, comes back by that path while it's still a program; Claude Code's own versioned binary comes back as `claude`, since an update removes it. Session ids come from the agents' own files, never from hooks: Codex's rollout file it holds open or the newest one for that folder, OpenCode's `session list`, and for Claude the transcript in its project folder that grew while that terminal printed, or the only one written since it started. The line is pasted once the shell turns bracketed paste on, so zsh, fish and bash 5.1+ show it at the prompt and Enter runs it; typing first cancels it. An agent whose session can't be told apart opens its picker instead.
- **Every worktree is compared with the branch it was made from.** Making a worktree records `git config branch.<name>.heatblast-base <ref>`: the ref it really started from, never a commit id, so later commits on that branch aren't counted as this one's. With Fetch first and a local `main` that was behind, that's `origin/main`, or other people's commits would count. `git branch -m` carries the key over and deleting the branch removes it. Worktrees made elsewhere use Git's reflog, "Created from X", when X still exists, read once per branch; otherwise the project's base. A recorded branch that's gone falls back with a note. One function answers this for every worktree (`git::worktree_bases`), and the count, the FILES colours, the Since list and its tab all use it.
- **Staging goes through Git itself** (`scm.rs`). git2 writes the index with its own code, which mishandles sparse index, fsmonitor and untracked-cache data and runs LFS filters differently from the `git` agents use; gix has no stable staging API. So reading is `git status --porcelain=v2`, `git diff --cached` and `git diff`, and writing is `add --all`, `restore --staged` (`rm --cached` before the first commit), `restore --worktree` and, for hunks, `apply --cached` and `apply --reverse`, as VS Code, lazygit and magit do. Paths go on standard input, NUL-separated, as literal pathspecs, so `*`, `-rf`, names with newlines and names that aren't UTF-8 mean only themselves. A hunk is cut byte for byte from a fresh diff of its file and sent only if it's the hunk shown: each hunk carries an FNV-1a digest of every line as Git wrote it, cut-off long lines and bytes that aren't UTF-8 included, so a change hidden past what's drawn still counts, so an agent's edit in between gives "changed since shown", not a wrong hunk; `git apply` checks the context itself, which keeps repeated lines straight. Picked lines are cut out as `git add -p` and git-gui do it: only the side being written changes (an added line not picked is left out, a removed one becomes context; the other way round for unstage and discard), so the side Git matches stays exactly as read. Part of a new or deleted file becomes a change to the one name on both sides, and a rename's hunks apply to its new name, so the rename stays; a mode change stays with the file. A new file's diff comes from Git itself, marked as intended in a private index copy, and the Changes part writes new files exactly as `git diff` would, so the two can be matched; if a filter or line endings make them differ, it says so rather than "changed since shown". A line with no newline at the end of the file must go with the line beside it, or there's no file the lines describe; Heatblast says so instead of guessing. The Changes part reads with `--no-renames`, so a file and its copy under a new name are two files, each of which can be staged. Actions run one at a time per worktree; a read that started before an action finished is thrown away, so rows never jump back, and the files show as pending until one lands. Another Git's `index.lock` is waited on for 2 s, then Git's message is shown; the lock is never deleted. A Git that runs out of time gets SIGTERM first, so it removes its lock, and SIGKILL 2 s later.
- **One read for the whole panel, in parallel.** Each Git process costs tens of milliseconds to start in a big repository, so the panel's reads that don't depend on each other run at once on one private index copy: status, the staged diff, the unstaged diff, and where the branch split followed by its diff and staged names. The copy's path is read from `.git` rather than asked of Git. Staged lines are coloured from the index, not the disk, which may differ. A conflicted file's combined diff (`diff --cc`) is skipped by the parser instead of joining the file before it.
- **The right sidebar is three panels.** CHANGES and FILES are trees over one diff, drawn by the same row code (`file_tree::tree_row`) and sorted by the same key (`file_tree::SortKey`); both stay cheap because the diff behind them is collected only while it's on screen (the panel or the Changes tab is showing).
- **History shows ten commits at a time** (`history.rs`). Each read is anchored to the same Git commit until the snapshot changes, so merge order stays consistent as older pages are shown. Later requests prefetch progressively larger batches. A new HEAD, changed shallow boundary, or manual refresh reloads the history, as many commits as are shown, in one `git log`. That takes about 60 ms for 2,000 commits, which take 200 clicks to show, so the list never shrinks.
- **Go to File asks Git for the files and matches with Helix's matcher** (`file_search.rs`). The worktree cache excludes deleted paths, absent sparse-checkout files, submodules, and ignored untracked paths. File membership, index and ignore-rule changes refresh an open picker. The list read last opens at once, even if it's being read again, and the last results stay on screen, with the list they index, until the newer ones are ready, so nothing blinks while typing. Enter pressed before the search for what's typed finishes opens its best match once it does. A file picked from a list older than the disk that's gone since isn't opened. Matching is debounced and cancellable, keeps the best 200 results, and highlights the matching graphemes.
- **The editor is a library, not ours.** Writing an editor (undo, selections, wrapping, IME, search, big files) is a project of its own, and Zed's editor is GPL, which Heatblast can't use. `gpui-component`'s editor is Apache-2.0, built on the same GPUI 0.3 release, and has a rope, tree-sitter colours, undo, search and IME. Heatblast gives it the same grammars and colours as the diff, renames a few grammar captures to the names it knows (Markdown headings and links, escapes), and handles the files itself (`editor.rs`).
- **Editor saves check the current disk version before publishing** (`safe_write.rs`). The normal path stages and syncs a complete replacement, with Git-private staging for editor saves in a worktree. A file created since the save began is kept. Read-only files are refused, and an in-place save that needs to preserve the inode keeps a recovery copy until it has finished. A tab keeps edits made during a save, including when Save was chosen from a close or quit prompt. The editor works with LF internally and preserves the existing LF or CRLF endings when writing mixed files.
- **File icons follow VS Code's Material Icon Theme.** The icons and rules are imported from the published extension (`scripts/update-material-icons.py`), whose `material-icons.json` is the table VS Code itself uses, and embedded in the binary. A file is matched as VS Code does: its name with the folders it's in first, so a rule for `.github/workflows` beats one for the name alone, ignoring case; then each extension from the longest, so `app.test.ts` tries `test.ts` before `ts`, and `.env` falls to the extension `env`; then the theme's language rules. VS Code knows a file's language from its extensions' `contributes.languages`, so the import reads those from VS Code's built-in extensions too: `.zshrc` and `PKGBUILD` get the console icon that way. Language set in a file's first line or by the user isn't followed. Folders match by name, with an open and a closed icon. The full set (1,137 icons, about 1.2 MB with the rules) is kept rather than a hand-picked few. Icons are decoded once and drawn at 16 points. Both icon scripts check every SVG and build the new folder beside the old one before swapping, so a failed import leaves the icons as they were.
- **Every UI icon is Lucide.** Buttons, toggles, arrows and close marks were text characters from whatever font had them, so their sizes and weights didn't match. Now they're Lucide icons, copied from Lucide's own release by `scripts/update-lucide-icons.py` (only the 34 in use) and served by `icons::Assets`, Heatblast's asset source. The names live in one list in `icons.rs`, which makes the `Icon` enum; the script reads that list and writes `assets/lucide/embedded.rs` alongside the SVGs, and a test checks the two agree. They're served at `icons/<name>.svg`, the paths gpui-component's editor uses, so the editor's search bar and fold arrows draw too; before, the app had no asset source and those were blank. A test checks every path the editor asks for, using the library's own names, so a renamed icon fails a test instead of drawing nothing. GPUI tints an icon with its own colour, not its parent's, so an icon in a button follows the button's hover through a group.
- **Hover only makes things visible or invisible, never shows or hides them.** GPUI works out hover once to prepare a frame and again to paint it, with the mouse's hit test redone in between. A tab that slides under a still mouse, as when a new terminal opens before it, is hovered in one pass and not the other. An element hover showed (`hidden()`, then `flex()` on hover) is then painted without being prepared, and GPUI aborts with "must call prepaint before paint". That's how the unsaved tab's dot-to-× crashed the app on 18 December. Both are now laid out one over the other and swapped with `invisible()`/`visible()`, which only skips painting. `tabs_sliding_under_the_mouse_never_crash` reproduces the crash.
- **Pasted text can't run commands.** With bracketed paste on, a shell runs nothing pasted until Enter, unless the text ends the paste itself with `ESC [201~`. Pasted and dropped text go through one helper, which removes escape characters first.
- **A terminal says why it stopped.** A shell that exits within its first seconds, or fails, keeps its tab with the reason; a folder that's gone is refused rather than started somewhere else. A program that floods the terminal with queries (`yes $'\e[6n'`) can't grow the reply queue without limit. A terminal that isn't on screen doesn't redraw the window.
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
| `file_tree.rs` | The FILES panel, with its menu and keys, and the row and sort order both trees use |
| `file_ops.rs` | New File, New Folder, Rename and Delete: checking the path typed, never replacing, the Trash |
| `change_tree.rs` | The Staged and Changes trees: changed files under their folders, lone folders sharing a row |
| `scm.rs` | Staged and unstaged changes: reading them with `status` and two diffs, and stage, unstage and discard, a file or a hunk at a time |
| `workspace_scm.rs` | The CHANGES panel: its parts, rows, buttons and menu, and the per-worktree queue of actions |
| `saved_terminals.rs`, `workspace_restore.rs` | Saving each worktree's terminals and bringing them back after a restart |
| `agents.rs`, `workspace_agents.rs` | Knowing what runs in a terminal, and which Claude Code, Codex or OpenCode session it is, for the command typed back |
| `terminal/snapshot.rs`, `terminal/foreground.rs` | A terminal's last lines as text with colours, checked on the way back in; a shell's foreground process, folder and open files, from the OS |
| `history.rs` | The HISTORY panel's commits: which page to read next, and when to read them again |
| `file_search.rs` | Go to File: the worktree's file list, fuzzy matching, and its dialog |
| `find_in_files.rs` | Find in Files: the search on every core, and the SEARCH panel |
| `terminal/find.rs` | Find in a terminal: matches in its text and scrollback, and which to show |
| `truncated.rs` | Text cut off with an ellipsis that shows its whole self on hover, only when cut off |
| `paste.rs` | Pasting files and folders into a folder, picking free names |
| `copy.rs` | Copying a file or folder to a new name: staged, then renamed in without replacing |
| `safe_write.rs` | Writing a file whole: temporary file, sync, kept attributes, rename |
| `preview.rs` | Images for the viewer, and what Markdown and SVG files render as |
| `text.rs` | What counts as text: the binary sniff, the size limit, line endings, UTF-16 offsets, FNV-1a |
| `quit.rs` | Asking before every quit on macOS, through the app delegate |
| `icons.rs` | Lucide icons for the UI, one list of names, and the asset source that serves them to GPUI and the editor. `assets/lucide/embedded.rs` is generated. |
| `file_icons/` | Material file and folder icons and the rules that pick them. `assets/material-icons/embedded.rs` is generated. |
| `config.rs` | Saved projects and layout, merged with other copies on save |
| `logging.rs` | The log file and the panic hook |
| `terminal/` | PTY, drawing the grid, keys, mouse reports, colours, box-drawing glyphs, the environment shells get |
| `text_input.rs` | The one-line inputs in dialogs: an `Editor` of plain text operations, and the view around it |
| `workspace_tests.rs` | Tests that drive the real UI, and the benchmarks |
| `repo_cases_tests.rs` | Unusual repositories: odd names, renames, symlinks, submodules |
| `paths.rs` | How a path is shown: in full, with home as `~`. Every label and message uses it; Clippy refuses `Path::display` elsewhere (`clippy.toml`) |
| `scripts/bundle-macos.sh`, `scripts/install-macos.sh`, `assets/macos/` | The `.app` bundle, its Info.plist, entitlements and placeholder icon. The installer takes a lock, so two installs take turns, and puts the old app back if the new one can't be moved in |
| `scripts/update-lucide-icons.py`, `assets/lucide/` | Copying the Lucide icons in use from a release; the icons and ISC licence |
| `scripts/update-material-icons.py`, `assets/material-icons/` | Importing Material Icon Theme from its published extension; the icons, rules and MIT licence |
| `scripts/icon_import.py` | What both icon scripts share: checking an SVG, replacing a folder whole |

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
| `nucleo-matcher` 0.3 | Fuzzy matching for Go to File: Helix's matcher, tuned for paths (MPL-2.0) |
| `regex` 1, `globset` 0.4 | Find in Files: the text or pattern, and the files to include and exclude (ripgrep's globs). Both were already built for other crates. |
| `trash` 5.4 | Delete in the file tree: the Trash on macOS and Linux (freedesktop), the Recycle Bin on Windows. 5.4.2 is its last planned release; it's small and does one thing, so it's pinned rather than replaced |
| `tree-sitter`, `tree-sitter-highlight` 0.27 and 11 grammar crates | Syntax colours, with each grammar's own highlight queries |
| `alphanumeric-sort` | Sorting `file2` before `file10` in the tree |
| `shlex` | Quoting a dropped file's path for the shell |
| `unicode-segmentation`, `unicode-width` | Cursor movement and cell widths in text fields and terminals |
| `log`, `jiff` | The log file and its timestamps. `jiff` was already built for GPUI. |
| `dirs` | Where config and logs go on each platform |
| `tempfile` | Saving a file, or staging a copy: a temporary file or folder beside it, renamed into place |
| `objc2` (macOS) | Adding `applicationShouldTerminate:` to GPUI's app delegate |

Bundled data:
- [Material Icon Theme](https://github.com/material-extensions/vscode-material-icon-theme) 5.41.0 (MIT): file and folder icons and their rules. To update, download the extension from Open VSX and run `scripts/update-material-icons.py`, as its header says.
- [Lucide](https://github.com/lucide-icons/lucide) 1.94.0 (ISC): the 34 icons in use, Heatblast's and the ones gpui-component draws, from its official release rather than gpui-component's copy, so the version and licence are upstream's and the UI doesn't depend on gpui-component. To update, or to add an icon, see `scripts/update-lucide-icons.py`.

To install the Metal Toolchain, run `xcodebuild -downloadComponent MetalToolchain`. macOS updates can remove it, as the 27.3 update did; reinstall it the same way. People who only run the finished app don't need it. [Shaders and `runtime_shaders`](#shaders-and-runtime_shaders) explains the difference.

## Testing

`cargo test` runs 186 tests. They cover the watcher and refresh queue, ignore rules against Git's own answers, capped and collapsed diffs, word shading, syntax colours, the file tree (lazy reading, statuses rolled up, keyboard), sidebars that close, resize and are remembered, two copies saving the same config, unusual repositories (names with spaces, newlines or bytes that aren't UTF-8, renames, mode changes, deletions, symlinks, submodules, a detached HEAD, a bare repo, locked worktrees and one deleted by hand), Git commands on real temp repos, diff parsing, shared files, config, key and mouse encoding, colours, glyph geometry, text editing, tabs (moving, closing, what's shown next), the editor's file handling (line endings, byte-order marks, links and permissions kept on save, binary and oversized files refused, the cursor kept across a reload, every grammar's renamed captures), and real login shells in a PTY: typed keys arrive once, composed text is sent only when committed, and a program that asks gets mouse and focus reports. Window-level tests drive the whole app with its real key bindings: add a project, share `.env`, create a worktree by typing its name, unshare `.env` and remove its link, run `pwd` in its terminal, review the diff, and remove the worktree. Another opens files from the tree and the CHANGES panel into tabs, types into an editor, follows an agent's edit, keeps typed edits when the file changes underneath, saves a shared `.env` through its link, and answers the unsaved-changes prompts on save, close and quit. Others check that a save never replaces a file the tab hasn't seen; that two worktrees' Changes tabs close separately; that a diff hidden behind a tab catches up when the tab in front closes; that a dialog keeps Cmd-W from the tabs; that a worktree removed outside the app keeps its row until its tabs close; and that projects another copy adds or removes show up. Copies and saves are checked for what they keep (links, hard links, permissions, unwritable folders) and that a paste on APFS is a clone, and shared files for never sharing what Git wouldn't ignore. History is checked page by page, with a commit landing between pages and one made by an agent while the panel is open; Go to File by typing into the real dialog, picking with the arrows and opening with Enter, by a file made after it was first opened, and by matching 100,000 paths. File actions are checked in a real window: a mouse click that opens a file and keeps the keyboard in the tree for Enter to rename, a double click that gives it to the editor, New File typed in place in the selected folder and New Folder at the top, a taken name and `..` said under the field as they're typed, a clash only the disk knows about (case, on macOS) said there too, clicking away from an empty field and from a name, switching apps mid-name, Rename of a file and a folder with their tabs following, and Delete cancelled and done.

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
| The CHANGES panel, Zed's repo (`bench_changes_panel`) | Review since the base alone: 116 ms | Staged, unstaged, conflicts and the review together: 63 ms |
| The same, Flutter's repo, 187 files since the base | 375 ms | 292 ms |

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
- [x] **18 December 2026, two code reviews fixed:** every finding of two reviews of the whole codebase. Every way of quitting asks first, and every save checks the disk at that moment. Files are written whole, keeping links and attributes. Shared files are checked against Git's own ignore answer and their copies can't be overwritten mid-copy. Git commands time out and never take `index.lock`. Dialogs own the keyboard, worktrees removed outside the app keep their tabs reachable, and the diff keeps its place on reload. The Mac app has Edit, Window and Hide menus and the entitlements its terminals' programs need.
- [x] **18 December 2026, history and Go to File:** a HISTORY panel beside FILES and CHANGES with the worktree's commits, 10 at a time and more on request; Go to File (Cmd-P) in the selected worktree. The header names the project before the worktree, and each worktree row says how many terminals and changes it has, on a smaller second line.
- [x] **18 December 2026, file actions:** New File, New Folder, Rename and Move to Trash in the file tree, from its menu, two buttons and F2 / Cmd-Backspace, anywhere in the worktree; open tabs follow a rename.
- [x] **19 December 2026, names typed in place:** New File, New Folder and Rename are typed in the tree, as in VS Code and Zed, instead of a dialog that had the folder typed in its text. Problems show under the name as it's typed.
- [x] **19 December 2026, clicks keep the tree's keyboard:** clicking a file opens it but leaves the keyboard in the tree, so it can be renamed or deleted right away; a double click types in it. On a Mac, Enter renames and Cmd-↓ opens, as in Finder.
- [x] **20 December 2026, terminals and changes:** terminals come back after a restart, in their folders with their last lines, and what was running is typed at the prompt for Enter, agents as their resume command. Each worktree is compared with the branch it was made from. The CHANGES panel has Merge Changes, Staged Changes and Changes with stage, unstage and discard, a file or a hunk at a time, then the flat list since the base; the Changes tab shows what's uncommitted and the Since tab the whole review.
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
- **Editor tabs and the diff tabs aren't restored after a restart**, only terminals.
- **Binary files, Git LFS files, symlinks, submodules and type changes go a whole file at a time**, as in every Git client: a hunk of them means nothing on its own. A file too big to show gets hunk buttons once it's shown.
- **There's no commit box yet.** Commit in a terminal, or let the agent do it.
- **The editor is a text editor**, with colours, undo and search, but no completion, go-to-definition or formatting. That's the agent's job and your own editor's.
- **A background job that writes only to a file** (`make > log &`) doesn't count as running, so closing its terminal doesn't ask, though the shell stops it.
- **A worktree made again at the path of one removed outside the app** takes over the old one's open tabs.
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
- **A check followed by an action is a race.** Sharing checked that a name was free and then copied to it; Paste claimed the name and then copied into it. Building the copy elsewhere and renaming it in, with a rename that refuses to replace, makes "free" and "taken" one step. It also fixed speed: `fs::copy` clones on APFS only to a name that doesn't exist yet.
- **A Mac app's Quit doesn't always go through its windows.** The Dock, logging out and `osascript` ask the app delegate, not a window, and Cmd-Q reaches a window only while it's the main one, which a minimized window isn't. The prompt lived on the window, so all of those quit without asking. It now runs from the app, whichever way Quit came.
- **A test window isn't active unless told.** GPUI treats an inactive window as having nothing focused, so in a test a field never lost focus and blur never fired. The same rule meant that in the real app, switching to another app mid-name counted as clicking away and made the file.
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
