# Changelog

What's new in each version, for the people who use Heatblast. The app's update window and the GitHub release both show a version's part of this file.

## 0.4.0

- A new look: Heatblast Dark and Heatblast Light are now warm, with the logo's orange. If you never picked a theme, you'll see the dark one after updating. The old dark colours are still in the settings, as One Dark.
- Flames instead of status dots. One burns for as long as an agent is open: glowing while it works, yellow when it needs you, steady when it's done and you haven't looked. The words beside it say the same. Claude Code, Codex and OpenCode report this themselves, so it no longer comes and goes with what a terminal prints.
- Rename a worktree from its menu, in the list. That renames its branch; its folder stays where it is, and everything open in it keeps running.
- Fixed a bug where a restored terminal could have pnpm's full path typed at its prompt, such as `/Users/you/Library/pnpm/…/pnpm run dev`, instead of `pnpm run dev`.

## 0.3.1

- History has a line between a branch's own commits and the ones its base branch already has, so you can see what's new at a glance.
- Fixed a bug where a restored terminal could have `-zsh` typed at its prompt instead of the command or agent you were running.

## 0.3.0

- See two tabs side by side, such as an agent and its changes. Click the button beside **+**, press Cmd-\ or drag a tab to a side of the window. Two terminals side by side come back that way after a restart.
- Add a folder that isn't a Git repository, such as the one your repositories are in, and open terminals in it. Heatblast finds the repositories inside, up to two folders deep, and adds the ones you leave checked.
- Heatblast tells you when there's a new version, with a button at the bottom left. It downloads and installs it when you say so.
- The version is in the settings menu and in About Heatblast.
- Needs macOS 12 or later.

## 0.2.0

- Open links in the terminal with Cmd-click.
- Select several files in the tree, and move them by dragging.
- Syntax colours for Astro files.
- Select and copy text in rendered Markdown.
- Fn shortcuts, such as Fn-E for emoji, work instead of typing their letter.

## 0.1.0

- The first release.
