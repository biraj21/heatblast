//! Heatblast: every Git worktree of every project in one window, each with
//! its own terminals for coding agents, plus a diff view for review.

// Tests may print paths however suits them; the app uses paths::display.
#![cfg_attr(test, allow(clippy::disallowed_methods))]

mod agents;
mod avatars;
mod change_tree;
mod cleanup;
mod config;
mod copy;
mod diff;
mod editor;
mod file_icons;
mod file_ops;
mod file_search;
mod file_tree;
mod find_in_files;
mod focus;
mod git;
mod highlight;
mod history;
mod icons;
mod logging;
mod paste;
mod paths;
mod preview;
mod quit;
mod refresh;
#[cfg(test)]
mod repo_cases_tests;
mod repo_scan;
mod safe_write;
mod saved_terminals;
mod scm;
mod shared_files;
mod system_keys;
mod terminal;
mod text;
mod text_input;
mod theme;
mod truncated;
mod updates;
mod watch;
mod workspace;
mod worktree_include;

use futures::StreamExt as _;
use gpui::{
    App, Bounds, KeyBinding, Menu, MenuItem, OsAction, QuitMode, SystemMenuType, TitlebarOptions,
    WindowBounds, WindowOptions, actions, prelude::*, px, size,
};
use gpui_component::input as edit;
use gpui_platform::application;

use workspace::{
    ActivateTab, AddProject, CloseTab, FindInFiles, FocusLeftPane, FocusRightPane, GoToFile,
    Minimize, MoveTabAcross, NewTerminal, NewWorktree, NextTab, NextWorktree, PreviousTab,
    PreviousWorktree, Quit, Refresh, ShowChanges, ShowFiles, ShowHistory, ShowSettings,
    ToggleLeftSidebar, ToggleRightSidebar, Workspace, Zoom,
};

actions!(
    heatblast,
    [About, CheckForUpdates, Hide, HideOthers, ShowAll]
);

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
        // A terminal program gets Ctrl-H and Ctrl-M elsewhere, so these are
        // macOS's alone.
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-h", Hide, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-alt-h", HideOthers, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-m", Minimize, None),
        // Shift would make it a `<`.
        KeyBinding::new(if mac { "cmd-," } else { "ctrl-," }, ShowSettings, None),
        KeyBinding::new(keys("o"), AddProject, None),
        KeyBinding::new(keys("n"), NewWorktree, None),
        KeyBinding::new("tab", text_input::FocusNext, Some("Welcome")),
        KeyBinding::new("shift-tab", text_input::FocusPrev, Some("Welcome")),
        // Ctrl-Shift-` (Ctrl-~), as in VS Code and Zed. Before Cmd-T, so the
        // menu shows Cmd-T: the last binding added is the one it names.
        KeyBinding::new("ctrl-~", NewTerminal, None),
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
        // Two tabs side by side. Elsewhere than macOS it's with Shift, which
        // makes it |, as plain Ctrl-\ is a terminal's SIGQUIT.
        #[cfg(not(target_os = "macos"))]
        KeyBinding::new("ctrl-|", MoveTabAcross, None),
        KeyBinding::new(keys("\\"), MoveTabAcross, None),
        KeyBinding::new(keys("alt-left"), FocusLeftPane, None),
        KeyBinding::new(keys("alt-right"), FocusRightPane, None),
        // In an editor these add a cursor below or above, as there.
        KeyBinding::new(keys("alt-down"), NextWorktree, Some("!Input")),
        KeyBinding::new(keys("alt-up"), PreviousWorktree, Some("!Input")),
        KeyBinding::new(shift_keys("g"), ShowChanges, None),
        KeyBinding::new(shift_keys("e"), ShowFiles, None),
        KeyBinding::new(keys("r"), Refresh, None),
        KeyBinding::new(keys("p"), GoToFile, None),
        // Elsewhere than macOS, Ctrl-Shift-F in a terminal is its own find.
        KeyBinding::new(shift_keys("f"), FindInFiles, (!mac).then_some("!Terminal")),
        KeyBinding::new(keys("b"), ToggleLeftSidebar, None),
        KeyBinding::new(keys("alt-b"), ToggleRightSidebar, None),
    ];
    // Plain Ctrl-P too, as in VS Code, except in a terminal, where it's the
    // shell's previous command.
    if !mac {
        bindings.push(KeyBinding::new("ctrl-p", GoToFile, Some("!Terminal")));
    }
    // Cmd-1 to Cmd-8 show that tab; Cmd-9 the last.
    for n in 1..=9 {
        let ix = if n == 9 { usize::MAX } else { n - 1 };
        bindings.push(KeyBinding::new(keys(&n.to_string()), ActivateTab(ix), None));
    }
    bindings
        .into_iter()
        .chain(text_input::key_bindings())
        .chain(file_tree::key_bindings())
        .chain(file_search::key_bindings())
        .chain(editor::key_bindings())
        .collect()
}

/// Everything the app needs before it opens a window.
fn init(cx: &mut App) {
    if let Err(error) = cx.text_system().add_fonts(theme::bundled_fonts()) {
        log::warn!("the app's own fonts didn't load: {error:#}");
    }
    editor::init(cx);
    cx.bind_keys(key_bindings());
}

/// The menus, as macOS apps have them. Edit's items are the standard ones,
/// so the native panels (Add Project's folder picker) get Cut, Copy, Paste
/// and Undo too; in Heatblast's own views they send the code editor's
/// actions, which the terminal and text fields also take.
///
/// A copy that can't update itself has no Check for Updates.
fn menus(updates: bool) -> Vec<Menu> {
    let mut about = vec![MenuItem::action("About Heatblast", About)];
    if updates {
        about.push(MenuItem::action("Check for Updates…", CheckForUpdates));
    }
    vec![
        Menu::new("Heatblast").items(about.into_iter().chain([
            MenuItem::separator(),
            MenuItem::action("Settings…", ShowSettings),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Hide Heatblast", Hide),
            MenuItem::action("Hide Others", HideOthers),
            MenuItem::action("Show All", ShowAll),
            MenuItem::separator(),
            MenuItem::action("Quit Heatblast", Quit),
        ])),
        Menu::new("File").items([
            MenuItem::action("Add Project…", AddProject),
            MenuItem::action("New Worktree…", NewWorktree),
            MenuItem::separator(),
            MenuItem::action("Go to File…", GoToFile),
            MenuItem::action("Find in Files…", FindInFiles),
            MenuItem::action("New Terminal", NewTerminal),
            MenuItem::action("Save", editor::Save),
            MenuItem::action("Close Tab", CloseTab),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", edit::Undo, OsAction::Undo),
            MenuItem::os_action("Redo", edit::Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", edit::Cut, OsAction::Cut),
            MenuItem::os_action("Copy", edit::Copy, OsAction::Copy),
            MenuItem::os_action("Paste", edit::Paste, OsAction::Paste),
            MenuItem::os_action("Select All", edit::SelectAll, OsAction::SelectAll),
        ]),
        Menu::new("View").items([
            MenuItem::action("Files", ShowFiles),
            MenuItem::action("Changes", ShowChanges),
            MenuItem::action("History", ShowHistory),
            MenuItem::separator(),
            MenuItem::action("Toggle Left Sidebar", ToggleLeftSidebar),
            MenuItem::action("Toggle Right Sidebar", ToggleRightSidebar),
            MenuItem::separator(),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::action("Previous Tab", PreviousTab),
            MenuItem::action("Move Tab to Other Side", MoveTabAcross),
            MenuItem::action("Next Worktree", NextWorktree),
            MenuItem::action("Previous Worktree", PreviousWorktree),
            MenuItem::separator(),
            MenuItem::action("Refresh", Refresh),
        ]),
        Menu::new("Window").items([
            MenuItem::action("Minimize", Minimize),
            MenuItem::action("Zoom", Zoom),
        ]),
    ]
}

/// Quits from wherever the request came: the workspace asks first if need
/// be. With the window minimized, macOS sends menu actions to the app, not
/// the window, so this finds the window itself.
///
/// It runs deferred: an app-wide action handler runs while GPUI has the
/// window checked out, so reaching the workspace from there fails. And it
/// fails closed: a workspace that can't be reached is never taken to mean
/// there's nothing to ask about.
fn quit_from_anywhere(cx: &mut App) {
    cx.defer(|cx| {
        let workspace = cx
            .windows()
            .into_iter()
            .find_map(|w| w.downcast::<Workspace>());
        let Some(workspace) = workspace else {
            quit::quit(cx);
            return;
        };
        let asked = workspace.update(cx, |workspace, window, cx| {
            workspace.request_quit(window, cx)
        });
        if let Err(error) = asked {
            log::error!("not quitting: couldn't reach the window to ask first: {error}");
            quit::cancelled(cx);
        }
    });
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
            updates::install(cx);
            cx.set_menus(menus(updates::can_check(cx)));
            system_keys::install(cx, system_keys::to_menu_bar);
            // With no window focused, menu items still need somewhere to go.
            cx.on_action(|_: &Quit, cx| quit_from_anywhere(cx));
            #[cfg(target_os = "macos")]
            cx.on_action(|_: &About, cx| updates::about(cx));
            cx.on_action(|_: &CheckForUpdates, cx| updates::check(cx));
            cx.on_action(|_: &Hide, cx| cx.hide());
            cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
            cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
            // Quitting from the Dock, or at logout, asks the same way.
            let (ask, mut asked) = futures::channel::mpsc::unbounded();
            quit::install(ask);
            cx.spawn(async move |cx| {
                while asked.next().await.is_some() {
                    cx.update(quit_from_anywhere);
                }
            })
            .detach();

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

/// Live heap allocations across all malloc zones, excluding allocator reserves.
/// Only meaningful in a benchmark run on its own.
#[cfg(all(test, target_os = "macos"))]
fn heap_mib() -> f64 {
    let mut stats = std::mem::MaybeUninit::<libc::malloc_statistics_t>::uninit();
    // SAFETY: null selects all zones and malloc fills the supplied statistics.
    unsafe {
        libc::malloc_zone_statistics(std::ptr::null_mut(), stats.as_mut_ptr());
        stats.assume_init().size_in_use as f64 / (1024. * 1024.)
    }
}
