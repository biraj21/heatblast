//! Heatblast: every Git worktree of every project in one window, each with
//! its own terminals for coding agents, plus a diff view for review.

// Tests may print paths however suits them; the app uses paths::display.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod change_tree;
mod config;
mod diff;
mod editor;
mod file_icons;
mod file_tree;
mod git;
mod highlight;
mod icons;
mod logging;
mod paste;
mod paths;
mod refresh;
#[cfg(test)]
mod repo_cases_tests;
mod shared_files;
mod terminal;
mod text_input;
mod theme;
mod truncated;
mod watch;
mod workspace;

use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, QuitMode, TitlebarOptions, WindowBounds,
    WindowOptions, prelude::*, px, size,
};
use gpui_platform::application;

use workspace::{
    ActivateTab, AddProject, CloseTab, NewTerminal, NewWorktree, NextTab, NextWorktree,
    PreviousTab, PreviousWorktree, Quit, Refresh, ShowChanges, ShowFiles, ToggleLeftSidebar,
    ToggleRightSidebar, Workspace,
};

/// Shortcuts use Cmd on macOS. Elsewhere they use Ctrl+Shift, because plain
/// Ctrl+letter belongs to the programs running in the terminal.
fn key_bindings() -> Vec<KeyBinding> {
    let mac = cfg!(target_os = "macos");
    let m = if mac { "cmd" } else { "ctrl-shift" };
    let leak = |keys: String| -> &'static str { Box::leak(keys.into_boxed_str()) };
    let keys = |key: &str| leak(format!("{m}-{key}"));
    // With Shift too; elsewhere than macOS the usual keys have it already.
    let shift_keys = |key: &str| {
        leak(if mac {
            format!("cmd-shift-{key}")
        } else {
            format!("ctrl-shift-{key}")
        })
    };
    let mut bindings = vec![
        KeyBinding::new(keys("q"), Quit, None),
        KeyBinding::new(keys("o"), AddProject, None),
        KeyBinding::new(keys("n"), NewWorktree, None),
        KeyBinding::new(keys("t"), NewTerminal, None),
        KeyBinding::new(keys("w"), CloseTab, None),
        // Cmd-] and Cmd-[ indent in the editor, so tabs move with Shift, as
        // in other editors. Ctrl-Tab works everywhere.
        KeyBinding::new(shift_keys("]"), NextTab, None),
        KeyBinding::new(shift_keys("["), PreviousTab, None),
        KeyBinding::new(if mac { "cmd-}" } else { "ctrl-pagedown" }, NextTab, None),
        KeyBinding::new(if mac { "cmd-{" } else { "ctrl-pageup" }, PreviousTab, None),
        KeyBinding::new("ctrl-tab", NextTab, None),
        KeyBinding::new("ctrl-shift-tab", PreviousTab, None),
        KeyBinding::new(keys("alt-down"), NextWorktree, None),
        KeyBinding::new(keys("alt-up"), PreviousWorktree, None),
        KeyBinding::new(shift_keys("g"), ShowChanges, None),
        KeyBinding::new(shift_keys("e"), ShowFiles, None),
        KeyBinding::new(keys("r"), Refresh, None),
        KeyBinding::new(keys("b"), ToggleLeftSidebar, None),
        KeyBinding::new(keys("alt-b"), ToggleRightSidebar, None),
    ];
    // Cmd-1 to Cmd-8 show that tab; Cmd-9 the last.
    for n in 1..=9 {
        let ix = if n == 9 { usize::MAX } else { n - 1 };
        bindings.push(KeyBinding::new(keys(&n.to_string()), ActivateTab(ix), None));
    }
    bindings
        .into_iter()
        .chain(text_input::key_bindings())
        .chain(file_tree::key_bindings())
        .chain(editor::key_bindings())
        .collect()
}

/// Everything the app needs before it opens a window.
fn init(cx: &mut App) {
    editor::init(cx);
    cx.bind_keys(key_bindings());
}

fn menus() -> Vec<Menu> {
    vec![
        Menu::new("Heatblast").items([MenuItem::action("Quit Heatblast", Quit)]),
        Menu::new("File").items([
            MenuItem::action("Add Project…", AddProject),
            MenuItem::action("New Worktree…", NewWorktree),
            MenuItem::separator(),
            MenuItem::action("New Terminal", NewTerminal),
            MenuItem::action("Save", editor::Save),
            MenuItem::action("Close Tab", CloseTab),
        ]),
        Menu::new("View").items([
            MenuItem::action("Files", ShowFiles),
            MenuItem::action("Changes", ShowChanges),
            MenuItem::separator(),
            MenuItem::action("Toggle Left Sidebar", ToggleLeftSidebar),
            MenuItem::action("Toggle Right Sidebar", ToggleRightSidebar),
            MenuItem::separator(),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Previous Tab", PreviousTab),
            MenuItem::action("Next Worktree", NextWorktree),
            MenuItem::action("Previous Worktree", PreviousWorktree),
            MenuItem::separator(),
            MenuItem::action("Refresh", Refresh),
        ]),
    ]
}

fn main() {
    // Started from inside a Claude Code session, the terminals would inherit
    // `CLAUDECODE`, which makes `claude` refuse to start, and variables that
    // tie them to that session. `terminal::env` lists what goes and why.
    // This runs before any other thread exists, which is what makes changing
    // the environment safe. On Unix the terminals also remove these when
    // they start a shell; on Windows this is the only place it happens.
    let inherited: Vec<String> = std::env::vars_os()
        .filter_map(|(name, _)| name.into_string().ok())
        .collect();
    for name in terminal::env::inherited_to_remove(inherited) {
        unsafe { std::env::remove_var(name) };
    }
    logging::init();

    application()
        .with_assets(icons::Assets)
        .with_quit_mode(QuitMode::LastWindowClosed)
        .run(|cx: &mut App| {
            init(cx);
            cx.set_menus(menus());
            // With no window focused, menu items still need somewhere to go.
            cx.on_action(|_: &Quit, cx| cx.quit());

            let bounds = Bounds::centered(None, size(px(1280.), px(800.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(720.), px(420.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Heatblast".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |window, cx| {
                    cx.new(|cx| Workspace::new(config::Config::default_path(), window, cx))
                },
            )
            .detach_and_log_err(cx);
            cx.activate(true);
        });
}
