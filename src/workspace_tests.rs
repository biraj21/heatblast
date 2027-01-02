//! Drives the real workspace the way a person would: add a project, share a
//! file, create a worktree, type into its terminal, review its changes.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{MouseButton, TestAppContext, VisualTestContext, WindowHandle};

use super::*;
use crate::cleanup::{Group, Key};
use crate::editor::Disk;
use crate::git::tests::{git as run_git, repo};

fn open(
    cx: &mut TestAppContext,
    config_path: PathBuf,
) -> (WindowHandle<Workspace>, VisualTestContext) {
    cx.executor().allow_parking();
    cx.update(crate::init);
    let window = cx.add_window(move |window, cx| Workspace::new(config_path, window, cx));
    let cx = VisualTestContext::from_window(window.into(), cx);
    (window, cx)
}

/// Lets background work (Git, the PTY thread, file events) finish, polling
/// real time. The app's timers run on the test's clock, which moves on as
/// much as real time does, so the file watcher's settling delay passes. In
/// the 20 seconds allowed the clock never reaches the 30-second poll, so
/// nothing here passes because of the poll.
fn wait_for(
    cx: &mut VisualTestContext,
    what: &str,
    mut done: impl FnMut(&mut VisualTestContext) -> bool,
) {
    let started = Instant::now();
    let step = Duration::from_millis(25);
    loop {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "timed out waiting for {what}"
        );
        std::thread::sleep(step);
        cx.executor().advance_clock(step);
    }
}

/// What the notice says, if there's one. Not that folders can't be watched,
/// which is so where the tests run in a sandbox and isn't what they're about.
fn said(w: &Workspace) -> Option<String> {
    let text = w.notice.as_ref()?.text.to_string();
    let watching = w.watch_failed && text.starts_with("Heatblast can't watch these folders");
    (!watching).then_some(text)
}

fn selected_terminals(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Vec<Entity<TerminalView>> {
    workspace.read_with(cx, |w, _| {
        w.selected
            .as_ref()
            .and_then(|s| w.sessions.get(s))
            .map(|s| s.terminals().cloned().collect())
            .unwrap_or_default()
    })
}

/// The worktree's tabs, one letter each: Terminal, Editor, Changes, and
/// the review Since the base.
fn tab_kinds(workspace: &Entity<Workspace>, worktree: &Path, cx: &mut VisualTestContext) -> String {
    workspace.read_with(cx, |w, _| {
        w.sessions[worktree]
            .items
            .iter()
            .map(|item| match item {
                Item::Terminal { .. } => 'T',
                Item::Editor(_) => 'E',
                Item::Local => 'C',
                Item::Since => 'S',
            })
            .collect()
    })
}

fn same_path(a: &Path, b: &Path) -> bool {
    a.canonicalize().ok() == b.canonicalize().ok()
}

/// The first thing anyone sees: its button adds a project, and then one
/// beside it leads on to a worktree.
#[gpui::test]
async fn the_welcome_leads_to_a_first_worktree(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    cx.run_until_parked();

    let star = cx.debug_bounds("welcome-star").unwrap().center();
    cx.simulate_click(star, gpui::Modifiers::none());
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/biraj21/heatblast")
    );

    // And from the keyboard: Tab to Add project, then to the star. A button
    // is pressed when Enter comes up again.
    let enter = |cx: &mut VisualTestContext| {
        let keystroke = gpui::Keystroke::parse("enter").unwrap();
        cx.simulate_keystrokes("enter");
        cx.simulate_event(gpui::KeyUpEvent { keystroke });
        cx.run_until_parked();
    };
    cx.update(|_, cx| cx.open_url("about:blank"));
    cx.simulate_keystrokes("tab tab");
    enter(&mut cx);
    assert_eq!(
        cx.opened_url().as_deref(),
        Some("https://github.com/biraj21/heatblast")
    );
    assert!(!cx.did_prompt_for_paths());
    cx.simulate_keystrokes("shift-tab");
    enter(&mut cx);
    assert!(cx.did_prompt_for_paths());
    cx.simulate_path_prompt_response(|_| None);
    cx.run_until_parked();

    let add = cx.debug_bounds("welcome-add-project").unwrap().center();
    cx.simulate_click(add, gpui::Modifiers::none());
    cx.run_until_parked();
    let picked = root.clone();
    cx.simulate_path_prompt_response(move |_| Some(vec![picked]));
    wait_for(&mut cx, "the project to load", |cx| {
        workspace.read_with(cx, |w, _| w.projects.first().is_some_and(|p| p.loaded))
    });

    let new = cx.debug_bounds("welcome-new-worktree").unwrap().center();
    cx.simulate_click(new, gpui::Modifiers::none());
    cx.run_until_parked();
    workspace.update_in(&mut cx, |w, window, cx| {
        assert!(matches!(w.modal, Some(Modal::NewWorktree { .. })));
        w.close_modal(window, cx);
    });
    cx.run_until_parked();
    // By keyboard too, ahead of the sidebar's rows.
    cx.simulate_keystrokes("tab");
    enter(&mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        assert!(matches!(w.modal, Some(Modal::NewWorktree { .. })));
        w.close_modal(window, cx);
        w.select(root, window, cx);
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("welcome").is_none());
}

/// Tab never goes to a button that can't be seen, and there's always one to
/// see, even in the smallest window.
#[gpui::test]
async fn the_welcomes_buttons_fit_the_smallest_window(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    cx.simulate_resize(gpui::size(px(720.), px(420.)));
    let fit = |cx: &mut VisualTestContext, buttons: &[&'static str]| {
        cx.run_until_parked();
        let welcome = cx.debug_bounds("welcome").unwrap();
        assert!(welcome.bottom() <= px(420.), "{welcome:?}");
        for button in buttons {
            let bounds = cx.debug_bounds(button).unwrap();
            assert!(
                welcome.contains(&bounds.origin) && welcome.contains(&bounds.bottom_right()),
                "{button}: {bounds:?} in {welcome:?}"
            );
        }
    };
    fit(&mut cx, &["welcome-add-project", "welcome-star"]);
    workspace.update(&mut cx, |w, cx| {
        w.insert_project(root, cx);
        // With a long notice above it as well.
        w.show_error("Git said something long.\n".repeat(20));
    });
    fit(
        &mut cx,
        &[
            "welcome-new-worktree",
            "welcome-add-project",
            "welcome-star",
        ],
    );
}

#[gpui::test]
async fn new_worktree_starts_where_chosen(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    run_git(&root, &["switch", "-qc", "dev"]);
    fs::write(root.join("dev.txt"), "x").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "dev"]);
    run_git(&root, &["switch", "-q", "main"]);
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "the project to load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });

    // The base branch is filled in; the branch list comes from Git.
    cx.dispatch_action(NewWorktree);
    wait_for(&mut cx, "the branches", |cx| {
        workspace.read_with(cx, |w, _| {
            matches!(&w.modal, Some(Modal::NewWorktree { refs: Some(refs), .. }) if refs.branches.len() == 2)
        })
    });
    let chosen = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match &w.modal {
            Some(Modal::NewWorktree { start, .. }) => start.read(cx).selected_value().cloned(),
            _ => panic!("the dialog closed"),
        })
    };
    assert_eq!(chosen(&mut cx).as_deref(), Some("refs/heads/main"));

    // Pick dev in the dropdown, as a click on it does, then name the branch.
    workspace.update_in(&mut cx, |w, window, cx| {
        if let Some(Modal::NewWorktree { start, .. }) = &w.modal {
            start.update(cx, |start, cx| {
                start.set_selected_value(&"refs/heads/dev".to_string(), window, cx)
            });
        }
    });
    assert_eq!(chosen(&mut cx).as_deref(), Some("refs/heads/dev"));
    cx.simulate_keystrokes("f e a t / y enter");
    wait_for(&mut cx, "the worktree", |cx| {
        workspace.read_with(cx, |w, _| {
            w.modal.is_none()
                && w.selected
                    .as_ref()
                    .is_some_and(|s| s.ends_with("worktrees/app/feat-y"))
        })
    });
    let worktree = workspace.read_with(&cx, |w, _| w.selected.clone().unwrap());
    let head = |dir: &Path, rev: &str| git::run(dir, &["rev-parse", rev]).unwrap();
    assert_eq!(head(&worktree, "HEAD"), head(&root, "dev"));
}

#[gpui::test]
async fn new_worktree_selects_a_fully_qualified_project_base(cx: &mut TestAppContext) {
    let (dir, upstream) = repo();
    let root = dir.path().join("clone");
    run_git(
        &upstream,
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            root.to_str().unwrap(),
        ],
    );
    let root = root.canonicalize().unwrap();
    run_git(
        &root,
        &["remote", "add", "upstream", upstream.to_str().unwrap()],
    );
    run_git(&root, &["fetch", "-q", "upstream"]);
    run_git(
        &upstream,
        &["commit", "-qm", "upstream change", "--allow-empty"],
    );

    let base = "refs/remotes/upstream/main";
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| {
        w.insert_project(root.clone(), cx);
        w.config.project_mut(&root).unwrap().base_branch = Some(base.into());
        w.refresh_project(&root, cx);
    });
    wait_for(&mut cx, "the configured project base", |cx| {
        workspace.read_with(cx, |w, _| w.base_of(&root).as_deref() == Some(base))
    });
    cx.dispatch_action(NewWorktree);
    wait_for(&mut cx, "the branch choices", |cx| {
        workspace.read_with(cx, |w, _| {
            matches!(&w.modal, Some(Modal::NewWorktree { refs: Some(_), .. }))
        })
    });
    workspace.read_with(&cx, |w, cx| {
        let Some(Modal::NewWorktree {
            start,
            refs: Some(Refs { branches, remotes }),
            ..
        }) = &w.modal
        else {
            panic!("the dialog closed");
        };
        let chosen = start.read(cx).selected_value().map(String::as_str);
        assert_eq!(chosen, Some(base));
        assert_eq!(
            git::fetch_remote(branches, remotes, Some(&git::Checkout::New), chosen).as_deref(),
            Some("upstream")
        );
    });
    cx.simulate_keystrokes("f e a t / b a s e enter");
    wait_for(&mut cx, "the worktree", |cx| {
        workspace.read_with(cx, |w, _| w.modal.is_none())
    });
    let worktree = workspace.read_with(&cx, |w, _| w.selected.clone().unwrap());
    assert_eq!(
        git::resolve(&worktree, "HEAD"),
        git::resolve(&upstream, "main")
    );
    assert_ne!(git::resolve(&worktree, "HEAD"), git::resolve(&root, "main"));
}

#[test]
fn tells_existing_branches_from_new_ones() {
    use git::Checkout;
    let local = |name: &str| git::Branch {
        name: name.into(),
        full: format!("refs/heads/{name}"),
        upstream: None,
        tracks: None,
    };
    let remote = |remote: &str, name: &str| git::Branch {
        name: format!("{remote}/{name}"),
        full: format!("refs/remotes/{remote}/{name}"),
        upstream: Some((remote.into(), name.into())),
        tracks: None,
    };
    let branches = [
        local("main"),
        local("feat/login"),
        remote("origin", "fix/auth"),
        remote("origin", "main"),
        remote("upstream", "develop"),
        remote("origin", "develop"),
    ];
    let remotes = ["origin".to_string(), "upstream".to_string()];
    let checkout = |name: &str| git::checkout(&branches, &remotes, name);
    assert_eq!(checkout("feat/login"), Checkout::Local("feat/login".into()));
    let track = |branch: &str, upstream: &str| Checkout::Track {
        branch: branch.into(),
        upstream: upstream.into(),
    };
    assert_eq!(checkout("fix/auth"), track("fix/auth", "origin/fix/auth"));
    // Typed as it's listed: the remote branch, checked out under its own
    // name, never a local branch called `origin/fix/auth`.
    assert_eq!(
        checkout("origin/fix/auth"),
        track("fix/auth", "origin/fix/auth")
    );
    assert_eq!(
        checkout("origin/main"),
        Checkout::RemoteConflict {
            branch: "main".into(),
            upstream: "origin/main".into()
        }
    );
    // On two remotes: origin's.
    assert_eq!(checkout("develop"), track("develop", "origin/develop"));
    assert_eq!(
        checkout("upstream/develop"),
        track("develop", "upstream/develop")
    );
    assert_eq!(checkout("feat/new"), Checkout::New);
    assert_eq!(
        checkout("origin/new"),
        Checkout::HidesRemote("origin".into())
    );
}

#[gpui::test]
async fn full_worktree_flow(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join(".env"), "PORT=3000\n").unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();

    // Adding a project lists its worktrees and remembers it.
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "the project to load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.projects[0].worktrees.len(), 1);
        assert_eq!(w.projects[0].base().map(String::as_str), Some("main"));
    });
    assert_eq!(Config::load(&config_path).unwrap().projects[0].path, root);

    // Share .env, typed into the settings dialog.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_settings(root.clone(), window, cx)
    });
    cx.run_until_parked();
    let at = cx.debug_bounds("linked-file").unwrap().center();
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.simulate_keystrokes(". e n v enter");
    workspace.read_with(&cx, |w, _| {
        let files = &w.config.project(&root).unwrap().shared_files;
        assert_eq!(
            files.len(),
            1,
            "{:?}",
            w.modal.as_ref().map(|_| "modal open")
        );
        assert_eq!(files[0].path, ".env");
    });
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(&cx, |w, _| w.modal.is_none()));

    // A new worktree: typed branch name, shared file linked, terminal opened.
    cx.dispatch_action(NewWorktree);
    cx.simulate_keystrokes("f e a t / x enter");
    wait_for(&mut cx, "the worktree and its terminal", |cx| {
        workspace.read_with(cx, |w, _| {
            w.modal.is_none()
                && w.selected
                    .as_ref()
                    .is_some_and(|s| s.ends_with("worktrees/app/feat-x"))
        }) && selected_terminals(&workspace, cx).len() == 1
    });
    let worktree = workspace.read_with(&cx, |w, _| w.selected.clone().unwrap());
    assert_eq!(
        fs::read_to_string(worktree.join(".env")).unwrap(),
        "PORT=3000\n"
    );
    if cfg!(unix) {
        assert!(
            fs::symlink_metadata(worktree.join(".env"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
    }
    wait_for(&mut cx, "the sidebar to list it", |cx| {
        workspace.read_with(cx, |w, _| {
            w.projects[0].worktrees.iter().any(|t| {
                same_path(&t.entry.path, &worktree) && t.entry.branch.as_deref() == Some("feat/x")
            })
        })
    });

    // No longer sharing .env offers to remove the link made for it, which
    // removes only the link.
    if cfg!(unix) {
        workspace.update_in(&mut cx, |w, window, cx| {
            w.open_settings(root.clone(), window, cx)
        });
        workspace.update(&mut cx, |w, cx| w.remove_shared_file(&root, ".env", cx));
        wait_for(&mut cx, "the offer to remove links", |cx| {
            workspace.read_with(cx, |w, _| {
                matches!(&w.modal, Some(Modal::Settings { unlink: Some((path, links)), .. })
                    if path == ".env" && links.len() == 1)
            })
        });
        workspace.update(&mut cx, |w, cx| w.remove_links(&root, cx));
        wait_for(&mut cx, "the links to go", |cx| {
            workspace.read_with(cx, |w, _| {
                matches!(&w.modal, Some(Modal::Settings { note: Some(note), .. })
                    if note.contains("Removed 1 link to .env"))
            })
        });
        assert!(fs::symlink_metadata(worktree.join(".env")).is_err());
        assert_eq!(
            fs::read_to_string(root.join(".env")).unwrap(),
            "PORT=3000\n"
        );
        cx.simulate_keystrokes("escape");
    }

    // Keys typed in the window reach the shell, which runs in the worktree.
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    cx.simulate_keystrokes("p w d enter");
    wait_for(&mut cx, "pwd to print the worktree", |cx| {
        let screen = terminal.read_with(cx, |t, _| t.screen_text());
        screen
            .lines()
            .any(|line| line.ends_with("worktrees/app/feat-x"))
    });

    // A second terminal, by Ctrl-~ as in VS Code and Zed: from inside a
    // terminal, which mustn't take it. Then switching between them.
    cx.simulate_keystrokes("ctrl-~");
    assert_eq!(selected_terminals(&workspace, &mut cx).len(), 2);
    cx.dispatch_action(PreviousTab);
    assert_eq!(
        workspace.read_with(&cx, |w, _| w.sessions[&worktree].active),
        0
    );

    // Changes shows new files and edits since the branch split from main.
    fs::write(worktree.join("notes.txt"), "one\ntwo\n").unwrap();
    fs::write(worktree.join("README.md"), "hello\nagain\n").unwrap();
    cx.dispatch_action(ShowChanges);
    wait_for(&mut cx, "the diff", |cx| {
        workspace.read_with(cx, |w, _| {
            let diff = &w.sessions[&worktree].diff;
            diff.load == Load::Done && diff.files.len() == 2
        })
    });
    workspace.read_with(&cx, |w, _| {
        let diff = &w.sessions[&worktree].diff;
        let paths: Vec<_> = diff.files.iter().map(|f| f.label()).collect();
        assert_eq!(paths, ["notes.txt", "README.md"]);
        assert_eq!(diff.file_rows.len(), 2);
        assert!(matches!(diff.rows[0], Row::File(0)));
    });

    // Changes opened as a tab beside the terminal that was shown.
    assert_eq!(tab_kinds(&workspace, &worktree, &mut cx), "TCT");

    // Closing idle terminals needs no confirmation. A login shell that's
    // still starting up counts as running a program, so wait for both to
    // settle; on a busy machine that takes a moment.
    wait_for(&mut cx, "the shells to be idle", |cx| {
        selected_terminals(&workspace, cx)
            .iter()
            .all(|t| t.read_with(cx, |t, _| !t.has_running_process()))
    });
    cx.dispatch_action(ActivateTab(0));
    cx.dispatch_action(CloseTab);
    cx.dispatch_action(ActivateTab(usize::MAX));
    cx.dispatch_action(CloseTab);
    wait_for(&mut cx, "the terminals to close", |cx| {
        selected_terminals(&workspace, cx).is_empty()
    });

    // Deleting, as the worktree's menu does, asks first, then refuses to
    // lose uncommitted work silently.
    cx.dispatch_action(DeleteWorktree {
        path: worktree.clone(),
    });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the dirty-worktree warning", |cx| {
        cx.has_pending_prompt()
    });
    cx.simulate_prompt_answer("Delete Anyway");
    wait_for(&mut cx, "the worktree to go", |cx| {
        !worktree.exists() && workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 1)
    });
    // The shared original is untouched.
    assert_eq!(
        fs::read_to_string(root.join(".env")).unwrap(),
        "PORT=3000\n"
    );
    assert!(workspace.read_with(&cx, |w, _| w.selected.is_none()));
}

#[gpui::test]
async fn notices_worktrees_made_outside_the_app(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });

    // An agent runs `git worktree add` itself.
    let outside = root.parent().unwrap().join("by-agent");
    run_git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "agent/try",
            outside.to_str().unwrap(),
        ],
    );
    // Noticed through the file watcher, with no refresh asked for.
    wait_for(&mut cx, "the new worktree", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });

    // Picking any worktree of the repo adds the same project, not a second one.
    let main = git::main_worktree(&outside).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(main, cx));
    assert_eq!(workspace.read_with(&cx, |w, _| w.projects.len()), 1);
}

#[gpui::test]
async fn changes_show_up_without_polling_and_ignored_ones_cost_nothing(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    run_git(&root, &["commit", "-qam", "ignore target"]);
    fs::create_dir(root.join("target")).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    let changes = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            w.projects[0].worktrees.first().and_then(|t| t.changes())
        })
    };
    wait_for(&mut cx, "load", |cx| changes(cx) == Some(0));

    // An agent writes a file: the count follows within moments.
    fs::write(root.join("notes.txt"), "x").unwrap();
    wait_for(&mut cx, "the new file", |cx| changes(cx) == Some(1));
    let loads = workspace.read_with(&cx, |w, _| w.worktree_loads);

    // A build writing into an ignored folder: Git is asked once whether it
    // matters, and the changes aren't read again.
    for i in 0..50 {
        fs::write(root.join(format!("target/out{i}.o")), "x").unwrap();
    }
    wait_for(&mut cx, "the ignored folder to be learned", |cx| {
        workspace.read_with(cx, |w, _| {
            w.ignored_dirs
                .get(&w.projects[0].worktrees[0].entry.path)
                .is_some_and(|dirs| dirs.contains(Path::new("target")))
        })
    });
    fs::write(root.join("target/more.o"), "x").unwrap();
    for _ in 0..24 {
        std::thread::sleep(Duration::from_millis(25));
        cx.executor().advance_clock(Duration::from_millis(25));
        cx.run_until_parked();
    }
    assert_eq!(workspace.read_with(&cx, |w, _| w.worktree_loads), loads);
    assert_eq!(changes(&mut cx), Some(1));

    // A commit moves HEAD, which is noticed in `.git`.
    run_git(&root, &["add", "notes.txt"]);
    run_git(&root, &["commit", "-qm", "notes"]);
    let head = git::resolve(&root, "HEAD");
    wait_for(&mut cx, "the commit", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees[0].entry.head == head)
    });
}

#[gpui::test]
async fn the_review_catches_up_with_what_happened_while_hidden(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("README.md"), "hello\nmore\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let added = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let diff = &w.sessions.get(&worktree)?.diff;
            (diff.load != Load::Never && diff.reading.is_idle())
                .then(|| diff.files.iter().map(|f| f.additions).sum::<usize>())
        })
    };
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    wait_for(&mut cx, "the review", |cx| added(cx) == Some(1));

    // Out of sight behind FILES while an agent writes more.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::Files, window, cx)
    });
    let loads = workspace.read_with(&cx, |w, _| w.worktree_loads);
    fs::write(root.join("README.md"), "hello\nmore\nand more\n").unwrap();
    wait_for(&mut cx, "the write to be noticed", |cx| {
        workspace.read_with(cx, |w, _| w.worktree_loads > loads)
    });

    // Back to CHANGES: it shows what happened, with no refresh.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::Changes, window, cx)
    });
    wait_for(&mut cx, "the review to catch up", |cx| added(cx) == Some(2));
}

#[gpui::test]
async fn changes_show_as_a_tree_whose_folders_open_and_close(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir_all(root.join("src/ui")).unwrap();
    fs::write(root.join("src/ui/button.rs"), "x\n").unwrap();
    fs::write(root.join("src/lib.rs"), "x\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    // The Changes part's tree rows: folders and files.
    let rows = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let session = w.sessions.get(&worktree)?;
            (session.local.load != Load::Never).then(|| {
                session
                    .scm
                    .rows
                    .iter()
                    .filter(|row| {
                        matches!(
                            row,
                            scm_panel::PanelRow::Folder { .. } | scm_panel::PanelRow::File { .. }
                        )
                    })
                    .count()
            })
        })
    };
    // src/, ui/, button.rs, lib.rs
    wait_for(&mut cx, "the tree", |cx| rows(cx) == Some(4));

    workspace.update(&mut cx, |w, cx| {
        w.toggle_scm_folder(&worktree, crate::scm::Section::Unstaged, "src".into(), cx)
    });
    assert_eq!(rows(&mut cx), Some(1));

    // Asking to see a file inside a closed folder opens the folders above it.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_review(
            &worktree,
            Review::Local,
            Some(("src/ui/button.rs".into(), false)),
            window,
            cx,
        )
    });
    wait_for(&mut cx, "the folders to open", |cx| rows(cx) == Some(4));
}

/// The staged and unstaged files' names, once read and with nothing
/// pending.
fn local_parts(
    workspace: &Entity<Workspace>,
    worktree: &Path,
    cx: &mut VisualTestContext,
) -> Option<(Vec<String>, Vec<String>)> {
    workspace.read_with(cx, |w, _| {
        let session = w.sessions.get(worktree)?;
        let local = &session.local;
        let names = |files: &[FileDiff]| files.iter().map(|f| f.label()).collect::<Vec<_>>();
        (local.load != Load::Never && !session.scm.running && session.diff.reading.is_idle()).then(
            || {
                (
                    names(&local.files[..local.staged]),
                    names(&local.files[local.staged..]),
                )
            },
        )
    })
}

#[gpui::test]
async fn the_changes_panel_stages_unstages_and_discards(cx: &mut TestAppContext) {
    use scm_panel::{Part, Target, Verb};
    let (dir, root) = repo();
    fs::write(root.join("README.md"), "hello\nmore\n").unwrap();
    fs::write(root.join("new.txt"), "new\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    let parts = |cx: &mut VisualTestContext| local_parts(&workspace, &worktree, cx);
    let strings = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let both = |staged: &[&str], unstaged: &[&str]| Some((strings(staged), strings(unstaged)));
    wait_for(&mut cx, "the changes", |cx| {
        parts(cx) == both(&[], &["new.txt", "README.md"])
    });
    workspace.read_with(&cx, |w, _| {
        let session = &w.sessions[&worktree];
        assert_eq!(session.diff.since(), "main");
        let headers: Vec<_> = session
            .scm
            .rows
            .iter()
            .filter_map(|row| match row {
                scm_panel::PanelRow::Header(part) => Some(*part),
                _ => None,
            })
            .collect();
        assert_eq!(headers, [Part::Unstaged, Part::Since]);
    });

    // Staging one file: pending at once, then staged.
    let act = |cx: &mut VisualTestContext, part: Part, target: Target, verb: Verb| {
        workspace.update_in(cx, |w, window, cx| {
            w.act(&worktree, part, target, verb, window, cx)
        });
    };
    act(
        &mut cx,
        Part::Unstaged,
        Target::File("new.txt".into()),
        Verb::Stage,
    );
    workspace.read_with(&cx, |w, _| {
        assert!(
            w.sessions[&worktree]
                .scm
                .is_pending(Part::Unstaged, Path::new("new.txt"))
        );
    });
    wait_for(&mut cx, "new.txt staged", |cx| {
        parts(cx) == both(&["new.txt"], &["README.md"])
    });
    workspace.read_with(&cx, |w, _| {
        let session = &w.sessions[&worktree];
        assert!(!session.scm.is_pending(Part::Unstaged, Path::new("new.txt")));
        assert!(
            session
                .scm
                .rows
                .contains(&scm_panel::PanelRow::Header(Part::Staged))
        );
    });

    act(&mut cx, Part::Unstaged, Target::All, Verb::Stage);
    wait_for(&mut cx, "everything staged", |cx| {
        parts(cx) == both(&["new.txt", "README.md"], &[])
    });
    act(&mut cx, Part::Staged, Target::All, Verb::Unstage);
    wait_for(&mut cx, "everything unstaged", |cx| {
        parts(cx) == both(&[], &["new.txt", "README.md"])
    });

    // Discarding asks first, then puts the file back as it was.
    act(
        &mut cx,
        Part::Unstaged,
        Target::File("README.md".into()),
        Verb::Discard,
    );
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Discard Changes");
    wait_for(&mut cx, "README.md discarded", |cx| {
        parts(cx) == both(&[], &["new.txt"])
    });
    assert_eq!(
        fs::read_to_string(root.join("README.md")).unwrap(),
        "hello\n"
    );
    // A new file goes to the Trash; Cancel leaves it.
    act(
        &mut cx,
        Part::Unstaged,
        Target::File("new.txt".into()),
        Verb::Discard,
    );
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(root.join("new.txt").exists());
    act(
        &mut cx,
        Part::Unstaged,
        Target::File("new.txt".into()),
        Verb::Discard,
    );
    cx.run_until_parked();
    cx.simulate_prompt_answer("Move to Trash");
    wait_for(&mut cx, "new.txt trashed", |cx| parts(cx) == both(&[], &[]));
    assert!(!root.join("new.txt").exists());

    // A hunk, staged from the Changes tab that Cmd-Shift-G opens.
    let lines: String = (0..30).map(|i| format!("line {i}\n")).collect();
    fs::write(root.join("f.txt"), &lines).unwrap();
    run_git(&root, &["add", "f.txt"]);
    run_git(&root, &["commit", "-qm", "f"]);
    let edited = lines
        .replace("line 1\n", "one\n")
        .replace("line 25\n", "twenty-five\n");
    fs::write(root.join("f.txt"), &edited).unwrap();
    cx.dispatch_action(ShowChanges);
    wait_for(&mut cx, "the edit", |cx| parts(cx) == both(&[], &["f.txt"]));
    workspace.read_with(&cx, |w, _| {
        let session = &w.sessions[&worktree];
        assert!(matches!(session.active_item(), Some(Item::Local)));
        assert_eq!(session.local.files[0].hunks.len(), 2);
        assert!(matches!(
            session.local.rows[0],
            Row::Section(crate::scm::Section::Unstaged, 0)
        ));
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        let id = scm_panel::HunkId::at(&w.sessions[&worktree].local, 0, 1).unwrap();
        w.act_on_hunk(&worktree, &id, crate::scm::HunkAction::Stage, window, cx)
    });
    wait_for(&mut cx, "one hunk staged", |cx| {
        parts(cx) == both(&["f.txt"], &["f.txt"])
    });
    let staged = run_git_output(&root, &["diff", "--cached"]);
    assert!(
        staged.contains("+twenty-five") && !staged.contains("+one"),
        "{staged}"
    );
    workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        // Both headings now, and the staged one first.
        let sections: Vec<_> = local
            .rows
            .iter()
            .filter_map(|row| match row {
                Row::Section(section, _) => Some(*section),
                _ => None,
            })
            .collect();
        assert_eq!(
            sections,
            [crate::scm::Section::Staged, crate::scm::Section::Unstaged]
        );
        // One file in both parts counts once in the tab.
        assert_eq!(w.sessions[&worktree].scm.changed_files, 1);
    });

    // Lines picked: a click, then Shift-click to the other end.
    let changed = workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        assert_eq!(local.staged, 1);
        local.files[1].hunks[0]
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l.kind, LineKind::Added | LineKind::Removed))
            .map(|(ix, _)| ix)
            .collect::<Vec<_>>()
    });
    assert_eq!(changed.len(), 2, "-line 1 and +one");
    let hunk = workspace.read_with(&cx, |w, _| {
        scm_panel::HunkId::at(&w.sessions[&worktree].local, 1, 0).unwrap()
    });
    workspace.update(&mut cx, |w, cx| {
        w.pick_line(&worktree, &hunk, changed[0], false, cx);
        w.pick_line(&worktree, &hunk, changed[1], true, cx);
        // Context isn't picked, and a pick is one hunk's.
        w.pick_line(&worktree, &hunk, 0, false, cx);
    });
    let picked = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let session = &w.sessions[&worktree];
            session
                .scm
                .picked_in(&session.local, 1, 0)
                .map(|p| p.lines.iter().copied().collect::<Vec<_>>())
        })
    };
    assert_eq!(picked(&mut cx), Some(changed.clone()));
    // Discarding them asks first; Cancel keeps the pick and the file.
    let discard = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| {
            w.act_on_hunk(
                &worktree,
                &hunk,
                crate::scm::HunkAction::Discard,
                window,
                cx,
            )
        });
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
    };
    discard(&mut cx);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(root.join("f.txt")).unwrap(), edited);
    assert_eq!(picked(&mut cx), Some(changed.clone()));
    discard(&mut cx);
    cx.simulate_prompt_answer("Discard 2 Lines");
    wait_for(&mut cx, "the picked lines discarded", |cx| {
        parts(cx) == both(&["f.txt"], &[])
    });
    assert_eq!(
        fs::read_to_string(root.join("f.txt")).unwrap(),
        lines.replace("line 25\n", "twenty-five\n")
    );
    assert_eq!(picked(&mut cx), None);
}

fn run_git_output(dir: &Path, args: &[&str]) -> String {
    crate::git::run(dir, args).unwrap()
}

#[gpui::test]
async fn big_files_wait_behind_show_diff(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let big: String = (0..3000).map(|i| format!("generated {i}\n")).collect();
    fs::write(root.join("big.lock"), big).unwrap();
    fs::write(root.join("small.txt"), "a\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_changes(&worktree, None, window, cx);
    });
    let rows = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let diff = &w.sessions[&worktree].diff;
            (diff.load != Load::Never).then(|| {
                diff.rows
                    .iter()
                    .map(|row| match row {
                        Row::File(_) => 'F',
                        Row::Note(_) => 'N',
                        Row::Hunk(..) => 'H',
                        Row::Line(..) => 'L',
                        Row::Hidden(_) => 'X',
                        Row::Section(..) => 'S',
                    })
                    .collect::<String>()
            })
        })
    };
    wait_for(&mut cx, "the diff", |cx| rows(cx).is_some());
    // The big file is counted but not drawn; the small one is.
    assert_eq!(rows(&mut cx).as_deref(), Some("FNFHL"));
    workspace.read_with(&cx, |w, _| {
        let file = &w.sessions[&worktree].diff.files[0];
        assert!(file.collapsed);
        assert_eq!(file.additions, 3000);
    });

    workspace.update(&mut cx, |w, cx| {
        w.toggle_file_diff(&worktree, Review::Since, "big.lock".into(), cx)
    });
    wait_for(&mut cx, "the big file", |cx| {
        rows(cx).is_some_and(|rows| rows.len() > 3000)
    });
    let rows = rows(&mut cx).unwrap();
    assert!(rows.starts_with("FHLLL") && rows.ends_with("FHL"));
}

#[gpui::test]
async fn files_copy_and_paste_between_worktrees(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "src"]);
    let feat = git::tests::worktree_path(&root, "feat");
    git::add_worktree(&root, &feat, "feat", Some("main")).unwrap();
    let outside = dir.path().join("downloads/notes.txt");
    fs::create_dir_all(outside.parent().unwrap()).unwrap();
    fs::write(&outside, "from Finder").unwrap();

    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });
    let paths: Vec<PathBuf> = workspace.read_with(&cx, |w, _| {
        w.projects[0]
            .worktrees
            .iter()
            .map(|t| t.entry.path.clone())
            .collect()
    });
    let (main, feat) = (paths[0].clone(), paths[1].clone());
    let tree_of = |path: &Path, cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| {
            w.select(path.to_path_buf(), window, cx);
            w.show_panel(Panel::Files, window, cx);
            let tree = w.sessions[path].tree.as_ref().unwrap().0.clone();
            window.focus(&tree.read(cx).focus_handle(cx), cx);
            tree
        })
    };
    let (copy, paste) = if cfg!(target_os = "macos") {
        ("cmd-c", "cmd-v")
    } else {
        ("ctrl-c", "ctrl-v")
    };

    // Copy in one worktree: the path, as text too.
    let tree = tree_of(&main, &mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src/main.rs")));
    cx.simulate_keystrokes(copy);
    let text = cx.update(|_, cx| cx.read_from_clipboard().and_then(|c| c.text()));
    assert_eq!(text, Some(main.join("src/main.rs").display().to_string()));

    // Paste into a folder of another: a name that's taken gets " copy",
    // and the new file is shown and selected.
    let tree = tree_of(&feat, &mut cx);
    wait_for(&mut cx, "the tree", |cx| {
        tree.read_with(cx, |t, _| t.outline().contains(&"src".to_string()))
    });
    tree.update(&mut cx, |t, _| t.select(Some("src")));
    cx.simulate_keystrokes(paste);
    wait_for(&mut cx, "the pasted file", |cx| {
        tree.read_with(cx, |t, _| {
            t.selected() == Some(Path::new("src/main copy.rs"))
        })
    });
    assert_eq!(
        fs::read_to_string(feat.join("src/main copy.rs")).unwrap(),
        "fn main() {}\n"
    );

    // Files copied in Finder paste too; with nothing selected, at the top.
    cx.update(|_, cx| {
        cx.write_to_clipboard(gpui::ClipboardItem {
            entries: vec![gpui::ClipboardEntry::ExternalPaths(gpui::ExternalPaths(
                [outside.clone()].into_iter().collect(),
            ))],
        })
    });
    tree.update(&mut cx, |t, _| t.select(None));
    cx.simulate_keystrokes(paste);
    wait_for(&mut cx, "the file from Finder", |cx| {
        tree.read_with(cx, |t, _| t.selected() == Some(Path::new("notes.txt")))
    });
    assert_eq!(
        fs::read_to_string(feat.join("notes.txt")).unwrap(),
        "from Finder"
    );

    // A folder can't go inside itself; that's said, not attempted.
    tree.update(&mut cx, |t, _| t.select(Some("src")));
    cx.simulate_keystrokes(&format!("{copy} {paste}"));
    wait_for(&mut cx, "the error", |cx| {
        workspace.read_with(cx, |w, _| {
            w.notice
                .as_ref()
                .is_some_and(|n| n.is_error && n.text.contains("into itself"))
        })
    });
    assert!(!feat.join("src/src").exists());
}

#[gpui::test]
async fn the_file_tree_shows_the_worktree_as_it_changes(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(root.join(".gitignore"), "target/\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "src"]);
    fs::create_dir_all(root.join("target/debug")).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
    });
    let tree = workspace.read_with(&cx, |w, _| {
        w.sessions[&worktree].tree.as_ref().unwrap().0.clone()
    });
    let outline = |cx: &mut VisualTestContext| tree.read_with(cx, |t, _| t.outline());
    wait_for(&mut cx, "the top folder", |cx| {
        outline(cx) == ["src", "target", ".gitignore", "README.md"]
    });
    assert!(tree.read_with(&cx, |t, _| t.is_ignored("target")));
    assert!(!tree.read_with(&cx, |t, _| t.is_ignored("src")));

    // Clicking a folder opens it; ignored folders open too, dimmed inside.
    tree.update(&mut cx, |t, cx| t.activate(Path::new("src"), false, cx));
    tree.update(&mut cx, |t, cx| t.activate(Path::new("target"), false, cx));
    wait_for(&mut cx, "the folders to open", |cx| {
        outline(cx)
            == [
                "src",
                "  main.rs",
                "target",
                "  debug",
                ".gitignore",
                "README.md",
            ]
    });
    assert!(tree.read_with(&cx, |t, _| t.is_ignored("target/debug")));

    // The keyboard: up and down move; left goes to the folder a file is in,
    // then closes it; right opens it. The last click selected `target`.
    workspace.update_in(&mut cx, |_, window, cx| {
        window.focus(&tree.read(cx).focus_handle(cx), cx)
    });
    cx.simulate_keystrokes("down up up left");
    assert_eq!(
        tree.read_with(&cx, |t, _| t.selected().map(Path::to_path_buf)),
        Some("src".into())
    );
    cx.simulate_keystrokes("left");
    assert_eq!(outline(&mut cx)[..2], ["src", "target"]);
    cx.simulate_keystrokes("right");
    wait_for(&mut cx, "src to open again", |cx| {
        outline(cx)[1] == "  main.rs"
    });

    // An agent writes a file: it shows up, coloured as new, and so does its
    // folder.
    fs::write(root.join("src/new.rs"), "").unwrap();
    wait_for(&mut cx, "the new file", |cx| {
        outline(cx).iter().any(|row| row == "  new.rs")
            && tree.read_with(cx, |t, _| t.status("src/new.rs")) == Some(FileStatus::Untracked)
    });
    assert_eq!(
        tree.read_with(&cx, |t, _| t.status("src")),
        Some(FileStatus::Untracked)
    );

    // Clicking a file opens it in a tab; clicking it again shows that tab.
    tree.update(&mut cx, |t, cx| {
        t.activate(Path::new("src/main.rs"), false, cx)
    });
    tree.update(&mut cx, |t, cx| {
        t.activate(Path::new("README.md"), false, cx)
    });
    tree.update(&mut cx, |t, cx| {
        t.activate(Path::new("src/main.rs"), false, cx)
    });
    cx.run_until_parked();
    assert_eq!(tab_kinds(&workspace, &worktree, &mut cx), "EE");
    workspace.read_with(&cx, |w, cx| {
        let session = &w.sessions[&worktree];
        let Some(Item::Editor(editor)) = session.active_item() else {
            panic!("an editor should be shown");
        };
        assert_eq!(editor.read(cx).path(), worktree.join("src/main.rs"));
    });
    let saved = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        Config::load(&dir.path().join("config.json"))
            .unwrap()
            .layout
            .panel
    };
    assert_eq!(saved(&mut cx), Panel::Files);

    // A file in the Changes panel opens the diff, at that file, in a tab.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::Changes, window, cx);
        w.open_changes(&worktree, Some("src/new.rs".into()), window, cx);
    });
    wait_for(&mut cx, "the diff at the file", |cx| {
        workspace.read_with(cx, |w, _| {
            let session = &w.sessions[&worktree];
            session.showing_changes()
                && session.diff.load != Load::Never
                && session.diff.reveal.is_none()
        })
    });
    assert_eq!(tab_kinds(&workspace, &worktree, &mut cx), "ESE");
    assert_eq!(saved(&mut cx), Panel::Changes);
}

/// A picture is centred in its tab, whatever its shape: a tall one was once
/// given a box as tall as its shape asked for, past the bottom of the tab.
#[gpui::test]
async fn pictures_of_any_shape_stay_in_their_tab(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let svg = |width: u32, height: u32| {
        format!("<svg xmlns='http://www.w3.org/2000/svg' width='{width}' height='{height}'/>")
    };
    for (name, width, height) in [("tall", 108, 144), ("wide", 144, 18), ("huge", 900, 2400)] {
        let png = crate::preview::test_png(width, height);
        fs::write(root.join(format!("{name}.png")), png).unwrap();
        fs::write(root.join(format!("{name}.svg")), svg(width, height)).unwrap();
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    for name in ["tall", "wide", "huge"] {
        for kind in ["png", "svg"] {
            let file = format!("{name}.{kind}");
            let editor = workspace.update_in(&mut cx, |w, window, cx| {
                w.select(main.clone(), window, cx);
                w.open_file(&main, Path::new(&file), window, cx);
                match w.sessions[&main].active_item() {
                    Some(Item::Editor(editor)) => editor.clone(),
                    _ => panic!("{file} should open in a tab"),
                }
            });
            let id = if kind == "png" {
                wait_for(&mut cx, &file, |cx| {
                    editor.read_with(cx, |e, _| e.image_id()).is_some()
                });
                editor.read_with(&cx, |e, _| e.image_id().unwrap())
            } else {
                wait_for(&mut cx, &file, |cx| {
                    editor.read_with(cx, |e, cx| e.text(cx)).is_some()
                });
                editor.update_in(&mut cx, |e, window, cx| {
                    e.toggle_preview(&crate::editor::TogglePreview, window, cx)
                });
                let bytes = fs::read(root.join(&file)).unwrap();
                gpui::Image::from_bytes(gpui::ImageFormat::Svg, bytes).id
            };
            wait_for(&mut cx, &file, |_| crate::preview::holds_image(id));
            cx.update(|window, _| window.refresh());
            cx.run_until_parked();
            let frame = cx.debug_bounds("picture-frame").unwrap();
            let picture = cx.debug_bounds("picture").unwrap();
            assert!(
                picture.top() >= frame.top() && picture.bottom() <= frame.bottom(),
                "{file}: {picture:?} in {frame:?}"
            );
            assert_eq!(picture.center(), frame.center(), "{file}");
        }
    }
}

/// The rendered view's text is selected with the mouse or Select All and
/// copied, as on a web page, and only by a drag that starts in it.
#[gpui::test]
async fn rendered_markdown_is_selected_and_copied(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(
        root.join("notes.md"),
        "```py\n    first()\n    second()\n```\n\n# Title\n\nFirst paragraph.\n\n\
         ```sh\ncargo run\n```\n\nLast one.\n",
    )
    .unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.open_file(&main, Path::new("notes.md"), window, cx);
    });
    let notes = workspace.read_with(&cx, |w, _| match w.sessions[&main].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("notes.md should open in a tab"),
    });
    wait_for(&mut cx, "the text", |cx| {
        notes.read_with(cx, |e, cx| e.text(cx)).is_some()
    });
    notes.update_in(&mut cx, |e, window, cx| {
        e.toggle_preview(&crate::editor::TogglePreview, window, cx)
    });
    wait_for(&mut cx, "the preview", |cx| {
        cx.debug_bounds("markdown-preview").is_some()
    });

    let none = gpui::Modifiers::none();
    let bounds = cx.debug_bounds("markdown-preview").unwrap();
    let inside = bounds.origin + gpui::point(px(2.), px(2.));
    let end = bounds.bottom_right() - gpui::point(px(40.), px(4.));
    let drag = |from, cx: &mut VisualTestContext| {
        cx.simulate_mouse_down(from, MouseButton::Left, none);
        // Over the text on the way, as a hand's drag goes.
        for y in (0..200).step_by(6) {
            let over = bounds.origin + gpui::point(px(50.), px(y as f32));
            cx.simulate_mouse_move(over, MouseButton::Left, none);
        }
        cx.simulate_mouse_move(end, MouseButton::Left, none);
        cx.simulate_mouse_up(end, MouseButton::Left, none);
        cx.run_until_parked();
    };
    let (all, copy) = if cfg!(target_os = "macos") {
        ("cmd-a", "cmd-c")
    } else {
        ("ctrl-a", "ctrl-c")
    };
    let copied = |cx: &mut VisualTestContext| {
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    };

    // From the keyboard as soon as it's shown, with nothing clicked, and
    // again on coming back to its tab or from a dialog. Code keeps its
    // indentation.
    let copies_all = |when: &str, cx: &mut VisualTestContext| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("old".into()));
        cx.simulate_keystrokes(all);
        cx.simulate_keystrokes(copy);
        let text = copied(cx);
        assert!(
            text.starts_with("    first()\n    second()\n") && text.ends_with("Last one."),
            "{when}: {text:?}"
        );
    };
    copies_all("opened", &mut cx);
    cx.dispatch_action(NewTerminal);
    cx.run_until_parked();
    cx.dispatch_action(PreviousTab);
    cx.run_until_parked();
    copies_all("back to its tab", &mut cx);
    cx.simulate_click(inside, none);
    cx.dispatch_action(NewWorktree);
    cx.run_until_parked();
    // Nor does a drag in the dialog over it select it.
    drag(bounds.center(), &mut cx);
    let selected = |cx: &mut VisualTestContext| cx.update(gpui_base::TextSelection::selected_text);
    assert_eq!(selected(&mut cx).trim(), "");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    copies_all("back from a dialog", &mut cx);

    // From outside, such as a sidebar's edge, nothing is selected.
    drag(bounds.origin - gpui::point(px(20.), px(-60.)), &mut cx);
    assert_eq!(selected(&mut cx).trim(), "");

    // Across a heading, paragraphs and a code block.
    drag(inside, &mut cx);
    assert_ne!(selected(&mut cx).trim(), "");
    cx.simulate_keystrokes(copy);
    let text = copied(&mut cx);
    for part in [
        "    first()",
        "Title",
        "First paragraph.",
        "cargo run",
        "Last one.",
    ] {
        assert!(text.contains(part), "{part:?} isn't in {text:?}");
    }

    // The Edit menu's Copy, too.
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("old".into()));
    cx.dispatch_action(gpui_component::input::Copy);
    assert_eq!(copied(&mut cx), text);

    // A click lets go of it.
    cx.simulate_click(inside, none);
    assert_eq!(selected(&mut cx).trim(), "");
}

/// The keyboard stays with what's shown as previews are left, come back to,
/// renamed and turned back into text, and Copy takes only what's selected in
/// the one on screen.
#[gpui::test]
async fn markdown_previews_keep_the_keyboard(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("a.md"), "Alpha\n").unwrap();
    fs::write(root.join("b.md"), "Beta\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let preview = |name: &str, cx: &mut VisualTestContext| {
        let editor = workspace.update_in(cx, |w, window, cx| {
            w.select(main.clone(), window, cx);
            w.open_file(&main, Path::new(name), window, cx);
            match w.sessions[&main].active_item() {
                Some(Item::Editor(editor)) => editor.clone(),
                _ => panic!("{name} should open in a tab"),
            }
        });
        wait_for(cx, "the text", |cx| {
            editor.read_with(cx, |e, cx| e.text(cx)).is_some()
        });
        cx.dispatch_action(crate::editor::TogglePreview);
        cx.run_until_parked();
        assert!(editor.read_with(cx, |e, _| e.is_previewing()));
        editor
    };
    let (all, copy) = if cfg!(target_os = "macos") {
        ("cmd-a", "cmd-c")
    } else {
        ("ctrl-a", "ctrl-c")
    };
    let copied = |cx: &mut VisualTestContext| {
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("old".into()));
        cx.simulate_keystrokes(copy);
        cx.read_from_clipboard()
            .and_then(|item| item.text())
            .unwrap_or_default()
    };

    let a = preview("a.md", &mut cx);
    let b = preview("b.md", &mut cx);
    // One's selection isn't copied from the other.
    cx.dispatch_action(PreviousTab);
    cx.run_until_parked();
    cx.simulate_keystrokes(all);
    assert_eq!(copied(&mut cx), "Alpha");
    cx.dispatch_action(NextTab);
    cx.run_until_parked();
    assert_eq!(copied(&mut cx), "old");
    cx.simulate_keystrokes(all);
    assert_eq!(copied(&mut cx), "Beta");

    // Renamed to the other kind with a preview.
    b.update(&mut cx, |e, cx| e.moved_to(root.join("b.svg"), cx));
    cx.run_until_parked();
    cx.update(|window, cx| {
        let focus = b.read(cx).focus_handle(cx);
        assert!(focus.is_focused(window));
    });
    assert_eq!(copied(&mut cx), "old");

    // Its text takes what's typed again, also once there's nothing to
    // render.
    cx.dispatch_action(crate::editor::TogglePreview);
    cx.run_until_parked();
    cx.simulate_input("x");
    assert_eq!(b.read_with(&cx, |e, cx| e.text(cx)).unwrap(), "xBeta\n");
    cx.dispatch_action(PreviousTab);
    cx.run_until_parked();
    a.update(&mut cx, |e, cx| e.moved_to(root.join("a.txt"), cx));
    cx.run_until_parked();
    cx.simulate_input("y");
    assert_eq!(a.read_with(&cx, |e, cx| e.text(cx)).unwrap(), "yAlpha\n");
}

/// A tab that isn't shown renders nothing until it is, also once it's
/// renamed to the other kind with a preview.
#[gpui::test]
async fn a_hidden_preview_renamed_waits_to_be_shown(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("a.svg"), "Alpha\n").unwrap();
    fs::write(root.join("b.txt"), "Beta\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let open_file = |name: &str, cx: &mut VisualTestContext| {
        let editor = workspace.update_in(cx, |w, window, cx| {
            w.select(main.clone(), window, cx);
            w.open_file(&main, Path::new(name), window, cx);
            match w.sessions[&main].active_item() {
                Some(Item::Editor(editor)) => editor.clone(),
                _ => panic!("{name} should open in a tab"),
            }
        });
        wait_for(cx, "the text", |cx| {
            editor.read_with(cx, |e, cx| e.text(cx)).is_some()
        });
        editor
    };
    let a = open_file("a.svg", &mut cx);
    cx.dispatch_action(crate::editor::TogglePreview);
    cx.run_until_parked();
    open_file("b.txt", &mut cx);
    cx.run_until_parked();

    a.update(&mut cx, |e, cx| e.moved_to(root.join("a.md"), cx));
    cx.run_until_parked();
    assert!(a.read_with(&cx, |e, _| e.is_previewing() && !e.has_markdown()));
    cx.dispatch_action(PreviousTab);
    cx.run_until_parked();
    assert!(a.read_with(&cx, |e, _| e.has_markdown()));
    assert!(cx.debug_bounds("markdown-preview").is_some());

    // It has the keyboard, without a click in it first.
    let (all, copy) = if cfg!(target_os = "macos") {
        ("cmd-a", "cmd-c")
    } else {
        ("ctrl-a", "ctrl-c")
    };
    cx.simulate_keystrokes(all);
    cx.simulate_keystrokes(copy);
    let copied = cx.read_from_clipboard().and_then(|item| item.text());
    assert_eq!(copied.as_deref(), Some("Alpha"));
}

/// Fn-E and the like on a Mac, or the Windows key with a letter: whatever
/// has the keyboard, nothing is typed and the system gets its turn, once.
#[gpui::test]
async fn system_shortcuts_are_passed_on_and_never_typed(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("a.txt"), "text\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let passed = Rc::new(std::cell::Cell::new(0));
    cx.update(|_, cx| {
        let passed = passed.clone();
        crate::system_keys::install(cx, move |_| passed.set(passed.get() + 1));
    });
    // As the platform sends a key: what isn't handled, it goes on to type.
    // macOS and Windows type these keys' characters whatever `key_char` says,
    // so here they have it too.
    let press = |key: &'static str, system: bool, cx: &mut VisualTestContext| {
        let mut keystroke = gpui::Keystroke::parse(key).unwrap().with_simulated_ime();
        assert!(keystroke.key_char.is_some());
        keystroke.modifiers.function = system && cfg!(target_os = "macos");
        keystroke.modifiers.platform = system && !cfg!(target_os = "macos");
        cx.update(|window, cx| window.dispatch_keystroke(keystroke, cx));
    };
    // Types `qz`, with the system's keys between.
    let type_around = |what: &str, cx: &mut VisualTestContext| {
        press("q", false, cx);
        for key in ["e", "j", "shift-k", "space"] {
            let before = passed.get();
            press(key, true, cx);
            assert_eq!(passed.get(), before + 1, "{key} in {what}");
        }
        press("z", false, cx);
    };

    cx.run_until_parked();
    cx.update(|window, cx| window.blur(cx));
    type_around("nothing", &mut cx);

    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.open_terminal(&main, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        let Some(terminal) = selected_terminals(&workspace, cx).pop() else {
            return false;
        };
        !terminal
            .read_with(cx, |t, _| t.screen_text())
            .trim()
            .is_empty()
            && cx.update(|window, cx| terminal.read(cx).focus_handle(cx).is_focused(window))
    });
    type_around("a terminal", &mut cx);
    let terminal = selected_terminals(&workspace, &mut cx).pop().unwrap();
    let mut screen = String::new();
    wait_for(&mut cx, "the terminal's echo", |cx| {
        screen = terminal.read_with(cx, |t, _| t.screen_text());
        screen.contains("qz") || screen.contains("qe")
    });
    assert!(screen.contains("qz"), "{screen}");

    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&main, Path::new("a.txt"), window, cx);
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&main].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("a.txt should open in a tab"),
    });
    wait_for(&mut cx, "a.txt", |cx| {
        editor.read_with(cx, |e, cx| e.text(cx)).is_some()
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| state.update(cx, |s, cx| s.focus(window, cx)));
    cx.run_until_parked();
    type_around("the editor", &mut cx);
    assert_eq!(
        editor.read_with(&cx, |e, cx| e.text(cx)).as_deref(),
        Some("qztext\n")
    );

    // One with a binding is Heatblast's.
    let before = passed.get();
    let keys = if cfg!(target_os = "macos") {
        "fn-y"
    } else {
        "super-y"
    };
    cx.update(|_, cx| cx.bind_keys([gpui::KeyBinding::new(keys, Refresh, None)]));
    press("y", true, &mut cx);
    assert_eq!(passed.get(), before);

    // A dialog's text field.
    cx.dispatch_action(NewWorktree);
    cx.run_until_parked();
    type_around("a text field", &mut cx);
    workspace.read_with(&cx, |w, cx| match &w.modal {
        Some(Modal::NewWorktree { input, .. }) => assert_eq!(input.read(cx).text(), "qz"),
        _ => panic!("the dialog should be open"),
    });
}

#[gpui::test]
async fn images_show_and_markdown_previews(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("dot.png"), crate::preview::test_png(1, 1)).unwrap();
    // An image beside it, and one written into it.
    let embedded = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";
    fs::write(
        root.join("notes.md"),
        format!("# Notes\n\n![dot](dot.png)\n\n![embedded]({embedded})\n"),
    )
    .unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let open_tab = |name: &str, cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| {
            w.select(main.clone(), window, cx);
            w.open_file(&main, Path::new(name), window, cx);
        });
        workspace.read_with(cx, |w, _| match w.sessions[&main].active_item() {
            Some(Item::Editor(editor)) => editor.clone(),
            _ => panic!("{name} should open in a tab"),
        })
    };

    // An image opens in the viewer, not as "a binary file".
    let image = open_tab("dot.png", &mut cx);
    wait_for(&mut cx, "the image", |cx| {
        image.read_with(cx, |e, _| e.image()).is_some()
    });
    let said = image.read_with(&cx, |e, _| e.image().unwrap());
    assert!(said.starts_with("PNG · 1 × 1 · "), "{said}");
    let first = image.read_with(&cx, |e, _| e.image_id().unwrap());
    wait_for(&mut cx, "the image held", |_| {
        crate::preview::holds_image(first)
    });
    assert!(image.read_with(&cx, |e, _| e.unsupported()).is_none());
    // Replaced on disk, it's shown anew. (Read again now, not when the
    // file watcher gets to it.)
    fs::write(root.join("dot.png"), crate::preview::test_png(2, 1)).unwrap();
    image.update(&mut cx, |e, cx| e.check_disk(cx));
    wait_for(&mut cx, "the new image", |cx| {
        image
            .read_with(cx, |e, _| e.image())
            .is_some_and(|s| s.starts_with("PNG · 2 × 1"))
    });
    // The old picture is let go, and the new one on closing the tab.
    let second = image.read_with(&cx, |e, _| e.image_id().unwrap());
    wait_for(&mut cx, "the new image held", |_| {
        crate::preview::holds_image(second)
    });
    assert!(!crate::preview::holds_image(first));
    drop(image);
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    assert!(!crate::preview::holds_image(second));

    // An SVG's preview holds its picture while shown.
    let svg = "<svg xmlns='http://www.w3.org/2000/svg' width='4' height='4'/>";
    fs::write(root.join("icon.svg"), svg).unwrap();
    let icon = open_tab("icon.svg", &mut cx);
    wait_for(&mut cx, "icon.svg", |cx| {
        icon.read_with(cx, |e, cx| e.text(cx)).is_some()
    });
    let svg_id = gpui::Image::from_bytes(gpui::ImageFormat::Svg, svg.as_bytes().to_vec()).id;
    icon.update_in(&mut cx, |e, window, cx| {
        e.toggle_preview(&crate::editor::TogglePreview, window, cx)
    });
    wait_for(&mut cx, "the SVG's picture", |_| {
        crate::preview::holds_image(svg_id)
    });
    icon.update_in(&mut cx, |e, window, cx| {
        e.toggle_preview(&crate::editor::TogglePreview, window, cx)
    });
    assert!(!crate::preview::holds_image(svg_id));

    // Cmd-Shift-V shows a Markdown file rendered, and again its text.
    let notes = open_tab("notes.md", &mut cx);
    wait_for(&mut cx, "the text", |cx| {
        notes.read_with(cx, |e, cx| e.text(cx)).is_some()
    });
    workspace.update_in(&mut cx, |_, window, cx| {
        let focus = notes.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    let toggle = if cfg!(target_os = "macos") {
        "cmd-shift-v"
    } else {
        "ctrl-shift-v"
    };
    cx.simulate_keystrokes(toggle);
    assert!(notes.read_with(&cx, |e, _| e.is_previewing()));
    // Drawn, the image it names is held; back to the text, it's let go.
    let dot = root.join("dot.png");
    wait_for(&mut cx, "the preview's images, decoded", |_| {
        crate::preview::holds(&dot) && crate::preview::decoded_embedded(embedded)
    });
    // The preview keeps the keyboard, so the same key goes back.
    cx.simulate_keystrokes(toggle);
    assert!(!notes.read_with(&cx, |e, _| e.is_previewing()));
    assert!(!crate::preview::holds(&dot));
    assert!(!crate::preview::holds_embedded(embedded));
    // Closed while showing it, too.
    cx.simulate_keystrokes(toggle);
    wait_for(&mut cx, "the images again", |_| {
        crate::preview::holds(&dot) && crate::preview::holds_embedded(embedded)
    });
    drop(notes);
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    assert!(!crate::preview::holds(&dot));
    assert!(!crate::preview::holds_embedded(embedded));
    // A file with nothing to render stays as it is.
    fs::write(root.join("plain.txt"), "text\n").unwrap();
    let plain = open_tab("plain.txt", &mut cx);
    wait_for(&mut cx, "plain.txt", |cx| {
        plain.read_with(cx, |e, cx| e.text(cx)).is_some()
    });
    cx.simulate_keystrokes(toggle);
    assert!(!plain.read_with(&cx, |e, _| e.is_previewing()));

    // Renamed to an image's name, a text tab keeps its text and its edits.
    let state = plain.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| {
        state.update(cx, |s, cx| {
            s.set_selected_range(0..0, cx);
            s.focus(window, cx);
        })
    });
    cx.simulate_input("edited ");
    fs::rename(root.join("plain.txt"), root.join("plain.png")).unwrap();
    plain.update(&mut cx, |e, cx| e.moved_to(root.join("plain.png"), cx));
    cx.run_until_parked();
    plain.read_with(&cx, |e, cx| {
        assert_eq!(e.text(cx).as_deref(), Some("edited text\n"));
        assert!(e.is_dirty());
        assert!(e.image().is_none());
    });
}

#[gpui::test]
async fn files_open_in_tabs_and_follow_agents(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("app.py"), "print('hi')\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "app"]);
    fs::write(root.join(".env"), "PORT=3000\n").unwrap();
    let wt = git::tests::worktree_path(&root, "feat");
    git::add_worktree(&root, &wt, "feat", Some("main")).unwrap();
    let wt = git::listed_path(&root, &wt);
    // Shared the way Link mode shares it.
    #[cfg(unix)]
    std::os::unix::fs::symlink(root.join(".env"), wt.join(".env")).unwrap();

    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| {
            w.projects[0].loaded && w.projects[0].worktrees.len() == 2
        })
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_file(&wt, Path::new("app.py"), window, cx);
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    let text = |cx: &mut VisualTestContext| editor.read_with(cx, |e, cx| e.text(cx));
    wait_for(&mut cx, "the file to load", |cx| {
        text(cx).as_deref() == Some("print('hi')\n")
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    assert_eq!(state.read_with(&cx, |s, _| s.language_name()), "python");

    // An agent edits the file while it's open and untouched: it reloads.
    fs::write(wt.join("app.py"), "print('hi')\nprint('agent')\n").unwrap();
    wait_for(&mut cx, "the agent's edit", |cx| {
        text(cx).as_deref() == Some("print('hi')\nprint('agent')\n")
    });

    // Typing makes it edited; another change on disk then doesn't
    // overwrite the typing, and says so.
    cx.update(|window, cx| {
        state.update(cx, |s, cx| {
            s.set_selected_range(0..0, cx);
            s.focus(window, cx);
        })
    });
    cx.simulate_input("# mine\n");
    assert_eq!(
        text(&mut cx).as_deref(),
        Some("# mine\nprint('hi')\nprint('agent')\n")
    );
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
    fs::write(wt.join("app.py"), "print('agent again')\n").unwrap();
    wait_for(&mut cx, "the conflict", |cx| {
        editor.read_with(cx, |e, _| matches!(e.disk(), Disk::Changed(_)))
    });
    assert!(text(&mut cx).unwrap().starts_with("# mine"));

    // Saving asks first, then writes this version.
    cx.dispatch_action(crate::editor::Save);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save Anyway");
    cx.run_until_parked();
    assert_eq!(
        fs::read_to_string(wt.join("app.py")).unwrap(),
        "# mine\nprint('hi')\nprint('agent')\n"
    );
    assert!(!editor.read_with(&cx, |e, _| e.is_dirty()));
    assert!(editor.read_with(&cx, |e, _| *e.disk() == Disk::Same));

    // Closing a tab with edits asks; "Don't Save" closes it as it is.
    cx.simulate_input("x");
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    cx.simulate_prompt_answer("Don't Save");
    cx.run_until_parked();
    assert_eq!(tab_kinds(&workspace, &wt, &mut cx), "");
    assert!(
        fs::read_to_string(wt.join("app.py"))
            .unwrap()
            .starts_with("# mine\n")
    );

    // A shared `.env`, linked from the main worktree, follows changes made
    // through the main worktree, and saving keeps it a link.
    #[cfg(unix)]
    {
        workspace.update_in(&mut cx, |w, window, cx| {
            w.open_file(&wt, Path::new(".env"), window, cx)
        });
        let env = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
            Some(Item::Editor(editor)) => editor.clone(),
            _ => panic!("the file should open in a tab"),
        });
        let env_text = |cx: &mut VisualTestContext| env.read_with(cx, |e, cx| e.text(cx));
        wait_for(&mut cx, ".env to load", |cx| {
            env_text(cx).as_deref() == Some("PORT=3000\n")
        });
        fs::write(root.join(".env"), "PORT=4000\n").unwrap();
        wait_for(&mut cx, "the change through the main worktree", |cx| {
            env_text(cx).as_deref() == Some("PORT=4000\n")
        });
        let env_state = env.read_with(&cx, |e, _| e.state().unwrap());
        cx.update(|window, cx| {
            env_state.update(cx, |s, cx| {
                s.set_selected_range(0..0, cx);
                s.focus(window, cx);
            })
        });
        cx.simulate_input("DEBUG=1\n");
        cx.dispatch_action(crate::editor::Save);
        cx.run_until_parked();
        assert!(
            fs::symlink_metadata(wt.join(".env"))
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(root.join(".env")).unwrap(),
            "DEBUG=1\nPORT=4000\n"
        );
    }

    // A binary file that isn't an image opens a tab that says it can't be
    // edited here.
    fs::write(wt.join("data.bin"), b"\x00\x01\x02 binary\x00").unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&wt, Path::new("data.bin"), window, cx)
    });
    let binary = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    wait_for(&mut cx, "the binary file to be refused", |cx| {
        binary.read_with(cx, |e, _| e.unsupported()).is_some()
    });
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();

    // Quitting with unsaved edits asks, and Cancel keeps everything open.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&wt, Path::new("app.py"), window, cx)
    });
    let reopened = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    wait_for(&mut cx, "app.py to load again", |cx| {
        reopened.read_with(cx, |e, _| e.state()).is_some()
    });
    let state = reopened.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| state.update(cx, |s, cx| s.focus(window, cx)));
    cx.simulate_input("y");
    assert!(reopened.read_with(&cx, |e, _| e.is_dirty()));
    let quit = workspace.update_in(&mut cx, |w, window, cx| w.confirm_quit(window, cx));
    assert!(!quit);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!workspace.read_with(&cx, |w, _| w.quit_confirmed));
}

#[gpui::test]
async fn saving_never_replaces_a_file_it_has_not_seen(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("notes.txt"), "one\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let wt = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let file = wt.join("notes.txt");
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_file(&wt, Path::new("notes.txt"), window, cx);
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    let text = |cx: &mut VisualTestContext| editor.read_with(cx, |e, cx| e.text(cx));
    wait_for(&mut cx, "the file to load", |cx| {
        text(cx).as_deref() == Some("one\n")
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| {
        state.update(cx, |s, cx| {
            s.set_selected_range(0..0, cx);
            s.focus(window, cx);
        })
    });
    cx.simulate_input("A");

    // Changed on disk, maybe before any file event arrives: the close
    // prompt's Save asks too, and Cancel there keeps the tab and the file.
    fs::write(&file, "two\n").unwrap();
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    wait_for(&mut cx, "the conflict prompt", |cx| cx.has_pending_prompt());
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(tab_kinds(&workspace, &wt, &mut cx), "E");
    assert_eq!(fs::read_to_string(&file).unwrap(), "two\n");

    // Approving one disk version does not approve a later write.
    let saving = editor.update(&mut cx, |e, cx| e.save(cx));
    wait_for(&mut cx, "another conflict prompt", |cx| {
        cx.has_pending_prompt()
    });
    fs::write(&file, "three\n").unwrap();
    cx.simulate_prompt_answer("Save Anyway");
    assert!(!saving.await);
    assert_eq!(fs::read_to_string(&file).unwrap(), "three\n");
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));

    // A file that can't be read back marks the tab, and "Use the file on
    // disk" can't take it, so the edits stay edits.
    fs::write(&file, b"caf\xe9\n").unwrap();
    wait_for(&mut cx, "the unreadable file", |cx| {
        editor.read_with(cx, |e, _| matches!(e.disk(), Disk::Unreadable(_)))
    });
    editor.update(&mut cx, |e, cx| e.take_disk_version(cx));
    cx.run_until_parked();
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
    assert_eq!(text(&mut cx).as_deref(), Some("Aone\n"));
    // Saving over it asks.
    cx.dispatch_action(crate::editor::Save);
    wait_for(&mut cx, "the unreadable prompt", |cx| {
        cx.has_pending_prompt()
    });
    cx.simulate_prompt_answer("Save Anyway");
    wait_for(&mut cx, "the save", |cx| {
        !editor.read_with(cx, |e, _| e.is_dirty())
    });
    assert_eq!(fs::read_to_string(&file).unwrap(), "Aone\n");

    // Pasted Windows line breaks come in as plain ones.
    cx.write_to_clipboard(gpui::ClipboardItem::new_string("x\r\ny\r\n".into()));
    cx.update(|window, cx| {
        state.update(cx, |s, cx| {
            s.set_selected_range(0..0, cx);
            s.focus(window, cx);
        })
    });
    cx.dispatch_action(gpui_component::input::Paste);
    cx.run_until_parked();
    assert_eq!(text(&mut cx).as_deref(), Some("x\ny\nAone\n"));

    // An agent's edit to the saved file reloads it as one step Undo takes
    // back.
    editor.update(&mut cx, |e, cx| e.save(cx)).await;
    fs::write(&file, "agent\n").unwrap();
    wait_for(&mut cx, "the reload", |cx| {
        text(cx).as_deref() == Some("agent\n")
    });
    cx.dispatch_action(gpui_component::input::Undo);
    cx.run_until_parked();
    assert_eq!(text(&mut cx).as_deref(), Some("x\ny\nAone\n"));
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
}

#[gpui::test]
async fn tabs_dialogs_and_vanished_worktrees_behave(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let feat = root.parent().unwrap().join("feat");
    run_git(
        &root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            "feat",
            feat.to_str().unwrap(),
        ],
    );
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| {
            w.projects[0].loaded && w.projects[0].worktrees.len() == 2
        })
    });
    let paths: Vec<PathBuf> = workspace.read_with(&cx, |w, _| {
        w.projects[0]
            .worktrees
            .iter()
            .map(|w| w.entry.path.clone())
            .collect()
    });
    let (main, other) = (paths[0].clone(), paths[1].clone());
    // The diff is only on screen through its tab.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::Files, window, cx)
    });
    for path in [&main, &other] {
        workspace.update_in(&mut cx, |w, window, cx| {
            w.select(path.clone(), window, cx);
            w.open_changes(path, None, window, cx);
        });
    }
    cx.run_until_parked();

    // Closing one worktree's review tab leaves the other's.
    workspace.update_in(&mut cx, |w, window, cx| w.close_item(&main, 0, window, cx));
    assert_eq!(tab_kinds(&workspace, &main, &mut cx), "");
    assert_eq!(tab_kinds(&workspace, &other, &mut cx), "S");

    // The Changes tab hidden behind a file while an agent works, then shown
    // by closing the file: it shows what changed meanwhile.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&other, Path::new("README.md"), window, cx)
    });
    fs::write(other.join("agent.txt"), "new\n").unwrap();
    // Asked for, as the file watcher has a test of its own.
    workspace.update(&mut cx, |w, cx| {
        w.refresh_worktree(other.clone(), None);
        w.run_jobs(cx);
    });
    wait_for(&mut cx, "the count", |cx| {
        workspace.read_with(cx, |w, _| {
            w.worktree(&other).and_then(Worktree::changes) == Some(1)
        })
    });
    let files = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| w.sessions[&other].diff.files.len())
    };
    assert_eq!(files(&mut cx), 0, "the hidden diff isn't read");
    workspace.update_in(&mut cx, |w, window, cx| w.close_item(&other, 1, window, cx));
    wait_for(&mut cx, "the diff to catch up", |cx| files(cx) == 1);

    // A dialog keeps the keyboard: Cmd-W in it doesn't close the tab behind.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_settings(root.clone(), window, cx)
    });
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    assert_eq!(tab_kinds(&workspace, &other, &mut cx), "S");

    // Closing the dialog before the worktree is made, as during a slow
    // fetch, cancels it: nothing is made, and the dialog open now is left
    // alone.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.close_modal(window, cx);
        w.open_new_worktree(root.clone(), window, cx);
        if let Some(Modal::NewWorktree { input, .. }) = &w.modal {
            input.update(cx, |input, cx| input.set_text("later", cx));
        }
        w.create_worktree(window, cx);
        w.close_modal(window, cx);
        w.open_settings(root.clone(), window, cx);
    });
    for _ in 0..20 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(25));
    }
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    cx.run_until_parked();
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.projects[0].worktrees.len(), 2);
        assert!(matches!(w.modal, Some(Modal::Settings { .. })));
        assert_eq!(said(w), None);
        assert_eq!(w.selected.as_ref(), Some(&other));
    });
    assert!(git::resolve(&root, "refs/heads/later").is_none());
    workspace.update_in(&mut cx, |w, window, cx| w.close_modal(window, cx));

    // Removed from a terminal, a worktree with tabs keeps a row to reach
    // them, until they're closed.
    run_git(
        &root,
        &["worktree", "remove", "--force", other.to_str().unwrap()],
    );
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktree to be gone", |cx| {
        workspace.read_with(cx, |w, _| w.worktree(&other).is_some_and(|w| w.gone))
    });
    assert!(workspace.read_with(&cx, |w, _| w.sessions.contains_key(&other)));
    workspace.update_in(&mut cx, |w, window, cx| w.close_item(&other, 0, window, cx));
    workspace.read_with(&cx, |w, _| {
        assert!(w.worktree(&other).is_none());
        assert!(!w.sessions.contains_key(&other));
        assert!(w.selected.is_none());
    });
}

#[gpui::test]
async fn a_cancelled_fetch_that_fails_says_nothing(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    // A remote that can't be reached, so Fetch first fails.
    let nowhere = dir.path().join("nowhere");
    run_git(
        &root,
        &["remote", "add", "origin", nowhere.to_str().unwrap()],
    );
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });

    // Left open, the failure shows in the dialog.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_new_worktree(root.clone(), window, cx);
        if let Some(Modal::NewWorktree { input, .. }) = &w.modal {
            input.update(cx, |input, cx| input.set_text("feat", cx));
        }
        w.create_worktree(window, cx);
    });
    wait_for(&mut cx, "the error", |cx| {
        workspace.read_with(cx, |w, _| {
            matches!(&w.modal, Some(Modal::NewWorktree { error: Some(e), .. })
                if e.contains("Couldn't reach origin"))
        })
    });

    // Closed first, it's a Cancel: no banner afterwards.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.close_modal(window, cx);
        w.open_new_worktree(root.clone(), window, cx);
        if let Some(Modal::NewWorktree { input, .. }) = &w.modal {
            input.update(cx, |input, cx| input.set_text("feat", cx));
        }
        w.create_worktree(window, cx);
        w.close_modal(window, cx);
    });
    for _ in 0..40 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(25));
    }
    workspace.read_with(&cx, |w, _| {
        assert!(w.modal.is_none());
        assert_eq!(said(w), None);
        assert_eq!(w.projects[0].worktrees.len(), 1);
    });
}

#[gpui::test]
async fn go_to_file_finds_and_opens_files_in_the_selected_worktree(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir_all(root.join("src/terminal")).unwrap();
    fs::write(root.join("src/terminal/mod.rs"), "mod keys;\n").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "code"]);
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| w.select(main.clone(), window, cx));

    let search = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::GoToFile { search, .. }) => Some(search.clone()),
            _ => None,
        })
    };
    let results = |cx: &mut VisualTestContext| {
        search(cx).map_or(Vec::new(), |s| {
            s.read_with(cx, |s, _| {
                s.results()
                    .iter()
                    .map(|p| crate::paths::display(p))
                    .collect()
            })
        })
    };
    cx.dispatch_action(GoToFile);
    // Nothing typed: every file Git knows, ignored ones left out.
    fs::write(root.join(".env"), "SECRET=1\n").unwrap();
    wait_for(&mut cx, "the files", |cx| results(cx).len() == 4);
    assert!(!results(&mut cx).contains(&".env".to_string()));

    // Typed as a person would, then Down and Enter.
    cx.simulate_input("mod");
    wait_for(&mut cx, "the match", |cx| {
        results(cx) == ["src/terminal/mod.rs"]
    });
    cx.simulate_keystrokes("down enter");
    cx.run_until_parked();
    assert!(search(&mut cx).is_none(), "the dialog closes");
    assert_eq!(tab_kinds(&workspace, &main, &mut cx), "E");
    workspace.read_with(&cx, |w, cx| {
        let Item::Editor(editor) = &w.sessions[&main].items[0] else {
            panic!("an editor");
        };
        assert_eq!(editor.read(cx).path(), main.join("src/terminal/mod.rs"));
    });

    // A file made since is found the next time; Escape closes it.
    fs::write(root.join("notes.txt"), "later\n").unwrap();
    wait_for(&mut cx, "the file event", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&main].search_stale)
    });
    cx.dispatch_action(GoToFile);
    cx.simulate_input("notes");
    wait_for(&mut cx, "the new file", |cx| results(cx) == ["notes.txt"]);
    fs::remove_file(root.join("notes.txt")).unwrap();
    fs::write(root.join("other-notes.txt"), "while the picker is open\n").unwrap();
    wait_for(&mut cx, "the live replacement", |cx| {
        results(cx) == ["other-notes.txt"]
    });
    // Typing keeps the last results on screen until newer ones are ready.
    cx.simulate_input("z");
    assert_eq!(results(&mut cx), ["other-notes.txt"]);
    wait_for(&mut cx, "no match", |cx| results(cx).is_empty());
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(search(&mut cx).is_none());

    // Enter pressed before the search for what's typed finishes opens its
    // best match, not the first file listed before it.
    cx.dispatch_action(GoToFile);
    wait_for(&mut cx, "the list", |cx| {
        results(cx).first().map(String::as_str) == Some("other-notes.txt")
    });
    cx.simulate_input("readme");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the file to open", |cx| search(cx).is_none());
    assert_eq!(tab_kinds(&workspace, &main, &mut cx), "EE");
    workspace.read_with(&cx, |w, cx| {
        let Item::Editor(editor) = &w.sessions[&main].items[1] else {
            panic!("an editor");
        };
        assert_eq!(editor.read(cx).path(), main.join("README.md"));
    });
}

/// GPUI works out hover once to prepare a frame and again to paint it, with
/// the mouse's hit test redone in between. A tab sliding under a still mouse
/// is hovered in one and not the other, so hover may only make things on a
/// tab visible or invisible: one it showed would be painted unprepared, and
/// that aborts the app.
#[gpui::test]
async fn tabs_sliding_under_the_mouse_never_crash(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let env = "a-much-longer-name.env";
    for name in ["a", "b", env] {
        fs::write(root.join(name), "x\n").unwrap();
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(root.clone(), window, cx);
        w.open_file(&root, Path::new("a"), window, cx);
        w.open_file(&root, Path::new(env), window, cx);
    });
    let editor = workspace.read_with(&cx, |w, _| {
        w.sessions[&root].editors().nth(1).unwrap().clone()
    });
    wait_for(&mut cx, "the editable file", |cx| {
        editor.read_with(cx, |e, _| e.state().is_some())
    });
    cx.simulate_input("unsaved ");
    wait_for(&mut cx, "the edit", |cx| {
        editor.read_with(cx, |e, _| e.is_dirty())
    });

    // The first tab shown, and the unsaved one after it under the mouse.
    workspace.update_in(&mut cx, |w, window, cx| w.activate(&root, 0, window, cx));
    cx.run_until_parked();
    let tab = cx.debug_bounds("tab-1").expect("the unsaved tab");
    let mouse = gpui::point(tab.right() - gpui::px(4.), tab.center().y);
    cx.simulate_mouse_move(mouse, None, gpui::Modifiers::none());
    cx.run_until_parked();

    // A tab opened after the shown one slides the unsaved tab right, and it
    // is still under the mouse.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&root, Path::new("b"), window, cx)
    });
    cx.run_until_parked();
    let moved = cx.debug_bounds("tab-2").expect("the unsaved tab, moved");
    assert!(
        moved.left() > tab.left() && moved.contains(&mouse),
        "{moved:?}"
    );
}

#[gpui::test]
async fn a_close_save_keeps_edits_made_after_the_snapshot(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let file = root.join("notes.txt");
    fs::write(&file, "base\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(root.clone(), window, cx);
        w.open_file(&root, Path::new("notes.txt"), window, cx);
    });
    let editor = workspace.read_with(&cx, |w, _| {
        w.sessions[&root].editors().next().unwrap().clone()
    });
    wait_for(&mut cx, "the editable file", |cx| {
        editor.read_with(cx, |e, _| e.state().is_some())
    });
    cx.simulate_input("old ");
    fs::write(&file, "external\n").unwrap();
    cx.dispatch_action(CloseTab);
    cx.run_until_parked();
    cx.simulate_prompt_answer("Save");
    wait_for(&mut cx, "the conflict prompt", |cx| cx.has_pending_prompt());
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| {
        state.update(cx, |state, cx| {
            state.replace_all("new edit\n".to_string(), window, cx);
        })
    });
    cx.simulate_prompt_answer("Save Anyway");
    wait_for(&mut cx, "the earlier save to finish", |cx| {
        editor.read_with(cx, |editor, _| editor.can_move())
    });
    cx.run_until_parked();
    assert_eq!(fs::read_to_string(&file).unwrap(), "old base\n");
    assert_eq!(tab_kinds(&workspace, &root, &mut cx), "E");
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
}

#[gpui::test]
async fn files_are_made_renamed_and_trashed_from_the_tree(cx: &mut TestAppContext) {
    use crate::file_tree::{NewFile, NewFolder};
    let (dir, root) = repo();
    fs::create_dir_all(root.join("src/terminal")).unwrap();
    fs::write(root.join("src/terminal/mod.rs"), "mod keys;\n").unwrap();
    fs::write(root.join("src/main.rs"), "fn main() {}\n").unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "code"]);
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    // Focus leaving the name field counts only in the active window.
    cx.update(|window, _| window.activate_window());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let tree = workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
        w.sessions[&main].tree.as_ref().unwrap().0.clone()
    });
    let focus_tree = |cx: &mut VisualTestContext| {
        tree.update_in(cx, |tree, window, cx| {
            window.focus(&tree.focus_handle(cx), cx)
        });
    };
    let shown = |path: &'static str| {
        let tree = tree.clone();
        move |cx: &mut VisualTestContext| {
            tree.read_with(cx, |t, _| t.selected() == Some(Path::new(path)))
        }
    };
    // The name field, as text typed, what's picked in it, and its error.
    let field = |cx: &mut VisualTestContext| tree.read_with(cx, |t, cx| t.editing(cx));
    let drawn = |cx: &mut VisualTestContext| tree.update(cx, |t, cx| t.drawn(cx));
    let editor_paths = |cx: &mut VisualTestContext| -> Vec<PathBuf> {
        workspace.read_with(cx, |w, cx| {
            w.sessions[&main]
                .items
                .iter()
                .filter_map(|item| match item {
                    Item::Editor(editor) => Some(editor.read(cx).path().to_path_buf()),
                    _ => None,
                })
                .collect()
        })
    };
    wait_for(&mut cx, "the tree", |cx| {
        tree.read_with(cx, |t, _| t.outline().contains(&"src".to_string()))
    });

    // New File with a closed folder selected opens it, with an empty field
    // at its top: only the name is typed. The new file opens in a tab.
    focus_tree(&mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src")));
    cx.dispatch_action(NewFile);
    assert_eq!(field(&mut cx), Some((String::new(), String::new(), None)));
    wait_for(&mut cx, "src to open", |cx| {
        drawn(cx).contains(&"  main.rs".into())
    });
    assert_eq!(drawn(&mut cx)[..2], ["src", "  []"]);
    assert!(workspace.read_with(&cx, |w, _| w.modal.is_none()));
    cx.simulate_input("lib.rs");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the new file", shown("src/lib.rs"));
    assert!(field(&mut cx).is_none());
    assert!(main.join("src/lib.rs").is_file());
    assert_eq!(editor_paths(&mut cx), [main.join("src/lib.rs")]);

    // A taken name is said under the field as it's typed, and Enter does
    // nothing until it's fixed; Esc gives up.
    focus_tree(&mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src")));
    cx.dispatch_action(NewFile);
    cx.simulate_input("main.rs");
    assert_eq!(
        field(&mut cx).and_then(|(_, _, e)| e).as_deref(),
        Some("main.rs already exists here.")
    );
    assert!(drawn(&mut cx).contains(&"  ! main.rs already exists here.".into()));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(field(&mut cx).is_some());
    assert_eq!(
        fs::read_to_string(main.join("src/main.rs")).unwrap(),
        "fn main() {}\n"
    );
    cx.simulate_keystrokes("escape");
    assert!(field(&mut cx).is_none());
    assert!(!drawn(&mut cx).iter().any(|row| row.contains('[')));

    // So is `..`, which would leave the folder.
    tree.update(&mut cx, |t, _| t.select(None));
    cx.dispatch_action(NewFile);
    cx.simulate_input("../outside.txt");
    assert!(field(&mut cx).is_some_and(|(_, _, e)| e.is_some_and(|e| e.contains("`..`"))));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(!dir.path().join("outside.txt").exists());
    cx.simulate_keystrokes("escape");

    // What only the disk can say, that a name differing in case is taken
    // on a disk that ignores case, is said under the field too.
    if cfg!(target_os = "macos") {
        tree.update(&mut cx, |t, _| t.select(Some("src")));
        cx.dispatch_action(NewFile);
        cx.simulate_input("MAIN.rs");
        assert_eq!(field(&mut cx).and_then(|(_, _, e)| e), None);
        cx.simulate_keystrokes("enter");
        wait_for(&mut cx, "the disk's answer", |cx| {
            field(cx).is_some_and(|(_, _, e)| e.is_some_and(|e| e.contains("already exists")))
        });
        cx.simulate_keystrokes("escape");
    }

    // Clicking away from an empty field gives up; from a name, makes it,
    // folders and all, without opening anything.
    tree.update(&mut cx, |t, _| t.select(None));
    cx.dispatch_action(NewFolder);
    assert_eq!(drawn(&mut cx)[0], "[]");
    // Focus leaving is told from one drawn frame to the next, and the
    // field is always drawn before it can be clicked away from.
    cx.run_until_parked();
    focus_tree(&mut cx);
    cx.run_until_parked();
    assert!(field(&mut cx).is_none());
    cx.dispatch_action(NewFolder);
    cx.simulate_input("docs/drafts");
    cx.run_until_parked();
    // Switching to another app and back isn't clicking away.
    cx.deactivate_window();
    cx.update(|window, _| window.refresh());
    cx.run_until_parked();
    cx.update(|window, _| window.activate_window());
    cx.run_until_parked();
    assert_eq!(
        field(&mut cx).map(|(text, ..)| text).as_deref(),
        Some("docs/drafts")
    );
    assert!(!main.join("docs").exists());
    focus_tree(&mut cx);
    wait_for(&mut cx, "the new folder", shown("docs/drafts"));
    assert!(main.join("docs/drafts").is_dir());
    assert_eq!(editor_paths(&mut cx), [main.join("src/lib.rs")]);

    // Rename turns the row into a field with the name picked but not the
    // extension; the open tab follows.
    let rename = "f2";
    tree.update(&mut cx, |t, _| t.select(Some("src/lib.rs")));
    cx.simulate_keystrokes(rename);
    assert_eq!(field(&mut cx), Some(("lib.rs".into(), "lib".into(), None)));
    assert!(drawn(&mut cx).contains(&"  [lib.rs]".into()));
    cx.simulate_input("core");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the renamed file", shown("src/core.rs"));
    assert!(!main.join("src/lib.rs").exists());
    assert_eq!(editor_paths(&mut cx), [main.join("src/core.rs")]);

    // Renaming a folder takes the tabs of the files in it along.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&main, Path::new("src/terminal/mod.rs"), window, cx)
    });
    focus_tree(&mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src/terminal")));
    cx.simulate_keystrokes(rename);
    assert_eq!(
        field(&mut cx),
        Some(("terminal".into(), "terminal".into(), None))
    );
    cx.simulate_input("term");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the renamed folder", shown("src/term"));
    assert_eq!(
        editor_paths(&mut cx),
        [main.join("src/core.rs"), main.join("src/term/mod.rs")]
    );
    assert_eq!(
        fs::read_to_string(main.join("src/term/mod.rs")).unwrap(),
        "mod keys;\n"
    );

    // A click opens a file and leaves the keyboard in the tree, so it can
    // be renamed (Enter on a Mac, F2 everywhere) or deleted from there.
    let tree_focused = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| tree.read(cx).contains_focus(window, cx))
    };
    let shown_tab = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match w.sessions[&main].active_item() {
            Some(Item::Editor(editor)) => Some(editor.read(cx).path().to_path_buf()),
            _ => None,
        })
    };
    cx.run_until_parked();
    let row = cx
        .debug_bounds("tree-row-src/core.rs")
        .expect("the file's row")
        .center();
    workspace.update_in(&mut cx, |w, window, cx| w.activate(&main, 1, window, cx));
    cx.simulate_click(row, gpui::Modifiers::none());
    cx.run_until_parked();
    assert_eq!(shown_tab(&mut cx), Some(main.join("src/core.rs")));
    assert!(tree_focused(&mut cx));
    assert!(shown("src/core.rs")(&mut cx));
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "enter"
    } else {
        "f2"
    });
    assert_eq!(
        field(&mut cx),
        Some(("core.rs".into(), "core".into(), None))
    );
    cx.simulate_keystrokes("escape");
    assert!(tree_focused(&mut cx) && shown("src/core.rs")(&mut cx));

    // A double click gives the keyboard to the editor.
    cx.simulate_click(row, gpui::Modifiers::none());
    cx.simulate_event(gpui::MouseDownEvent {
        position: row,
        modifiers: gpui::Modifiers::none(),
        button: gpui::MouseButton::Left,
        click_count: 2,
        first_mouse: false,
    });
    cx.simulate_event(gpui::MouseUpEvent {
        position: row,
        modifiers: gpui::Modifiers::none(),
        button: gpui::MouseButton::Left,
        click_count: 2,
    });
    cx.run_until_parked();
    assert_eq!(shown_tab(&mut cx), Some(main.join("src/core.rs")));
    assert!(!tree_focused(&mut cx));

    // Delete asks first; Cancel keeps it. Moving it to the Trash closes its
    // tab, which held no edits.
    let delete = if cfg!(target_os = "macos") {
        "cmd-backspace"
    } else {
        "delete"
    };
    focus_tree(&mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src/core.rs")));
    cx.simulate_keystrokes(delete);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(main.join("src/core.rs").exists());
    focus_tree(&mut cx);
    tree.update(&mut cx, |t, _| t.select(Some("src/core.rs")));
    cx.simulate_keystrokes(delete);
    cx.simulate_prompt_answer(&format!("Move to {}", crate::file_ops::TRASH));
    wait_for(&mut cx, "the file to go", |cx| {
        !main.join("src/core.rs").exists() && editor_paths(cx).len() == 1
    });
    assert_eq!(editor_paths(&mut cx), [main.join("src/term/mod.rs")]);
    wait_for(&mut cx, "its row to go", |cx| {
        tree.read_with(cx, |t, _| {
            !t.outline().iter().any(|row| row.trim() == "core.rs")
        })
    });
}

/// Several rows are selected as in VS Code, and dragged into a folder or
/// the top, their tabs with them. What can't go says why and stays.
#[gpui::test]
async fn files_are_selected_together_and_moved_by_dragging(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir_all(root.join("lib/deep")).unwrap();
    fs::create_dir_all(root.join("old")).unwrap();
    for file in ["a.txt", "b.txt", "c.txt", "lib/deep/x.txt", "old/c.txt"] {
        fs::write(root.join(file), format!("{file}\n")).unwrap();
    }
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "files"]);
    let feat = git::tests::worktree_path(&root, "feat");
    git::add_worktree(&root, &feat, "feat", Some("main")).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    cx.update(|window, _| window.activate_window());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });
    let (main, feat) = workspace.read_with(&cx, |w, _| {
        let worktrees = &w.projects[0].worktrees;
        (
            worktrees[0].entry.path.clone(),
            worktrees[1].entry.path.clone(),
        )
    });
    let tree_of = |path: &Path, cx: &mut VisualTestContext| {
        let tree = workspace.update_in(cx, |w, window, cx| {
            w.select(path.to_path_buf(), window, cx);
            w.show_panel(Panel::Files, window, cx);
            w.sessions[path].tree.as_ref().unwrap().0.clone()
        });
        wait_for(cx, "the tree", |cx| {
            tree.read_with(cx, |t, _| t.outline().contains(&"README.md".to_string()))
                && cx.debug_bounds("tree-row-README.md").is_some()
        });
        tree
    };
    tree_of(&feat, &mut cx);
    let tree = tree_of(&main, &mut cx);
    let outline = |cx: &mut VisualTestContext| tree.read_with(cx, |t, _| t.outline());
    assert_eq!(
        outline(&mut cx),
        [
            "lib",
            "old",
            ".gitignore",
            "a.txt",
            "b.txt",
            "c.txt",
            "README.md"
        ]
    );
    let none = gpui::Modifiers::none();
    let shift = gpui::Modifiers::shift();
    let cmd = cx.update(|_, cx| gpui::Modifiers::secondary_key(cx));
    let row = |selector: &'static str, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        cx.debug_bounds(selector).expect(selector).center()
    };
    let click = |selector, modifiers, cx: &mut VisualTestContext| {
        let at = row(selector, cx);
        cx.simulate_click(at, modifiers);
        cx.run_until_parked();
    };
    let selected = |cx: &mut VisualTestContext| -> Vec<String> {
        let all = tree.read_with(cx, |t, _| t.all_selected());
        all.iter()
            .map(|p| p.to_string_lossy().replace('\\', "/"))
            .collect()
    };
    let start_drag = |selector, cx: &mut VisualTestContext| {
        let from = row(selector, cx);
        cx.simulate_mouse_down(from, MouseButton::Left, none);
        cx.simulate_mouse_move(from + gpui::point(px(8.), px(0.)), MouseButton::Left, none);
    };
    let drag = |from, to: gpui::Point<gpui::Pixels>, cx: &mut VisualTestContext| {
        start_drag(from, cx);
        cx.simulate_mouse_move(to, MouseButton::Left, none);
        cx.simulate_mouse_up(to, MouseButton::Left, none);
        cx.run_until_parked();
    };
    let tabs = |cx: &mut VisualTestContext| -> Vec<PathBuf> {
        workspace.read_with(cx, |w, cx| {
            let editors = w.sessions[&main].editors();
            editors.map(|e| e.read(cx).path().to_path_buf()).collect()
        })
    };

    // A click selects and opens one. Shift takes the rows to there, Cmd
    // adds or removes one, and neither opens anything.
    click("tree-row-a.txt", none, &mut cx);
    click("tree-row-c.txt", shift, &mut cx);
    assert_eq!(selected(&mut cx), ["a.txt", "b.txt", "c.txt"]);
    click("tree-row-b.txt", cmd, &mut cx);
    click("tree-row-README.md", cmd, &mut cx);
    assert_eq!(selected(&mut cx), ["README.md", "a.txt", "c.txt"]);
    assert_eq!(tabs(&mut cx), [main.join("a.txt")]);
    // A click on one of them lets go of the rest.
    click("tree-row-a.txt", none, &mut cx);
    assert_eq!(selected(&mut cx), ["a.txt"]);
    // From the keyboard, back over where it started too.
    cx.simulate_keystrokes("shift-down shift-down shift-up");
    assert_eq!(selected(&mut cx), ["a.txt", "b.txt"]);
    cx.simulate_keystrokes("shift-up shift-up");
    assert_eq!(selected(&mut cx), [".gitignore", "a.txt"]);
    // Rename is for one.
    cx.simulate_keystrokes("f2");
    assert!(tree.read_with(&cx, |t, cx| t.editing(cx)).is_none());

    // Copy takes them all.
    click("tree-row-a.txt", none, &mut cx);
    click("tree-row-b.txt", shift, &mut cx);
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-c"
    } else {
        "ctrl-c"
    });
    let copied = cx.update(|_, cx| cx.read_from_clipboard()).unwrap();
    assert_eq!(
        crate::file_tree::clipboard_files(&copied),
        [main.join("a.txt"), main.join("b.txt")]
    );

    // Dragged into a folder by one of them, all go, and so does the tab,
    // with what's typed in it.
    let editor = workspace.read_with(&cx, |w, _| {
        w.sessions[&main].editors().next().unwrap().clone()
    });
    wait_for(&mut cx, "a.txt to open", |cx| {
        editor.read_with(cx, |e, _| e.state().is_some())
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| {
        state.update(cx, |state, cx| {
            state.replace_all("typed\n".to_string(), window, cx);
        })
    });
    // While the file is being saved nothing moves.
    editor.update(&mut cx, |e, cx| e.set_moving(true, cx));
    let lib = row("tree-row-lib", &mut cx);
    drag("tree-row-b.txt", lib, &mut cx);
    assert!(workspace.read_with(&cx, |w, _| said(w).unwrap().contains("being saved")));
    assert!(main.join("a.txt").exists() && main.join("b.txt").exists());
    editor.update(&mut cx, |e, cx| e.set_moving(false, cx));
    assert_eq!(selected(&mut cx), ["a.txt", "b.txt"]);
    drag("tree-row-b.txt", lib, &mut cx);
    wait_for(&mut cx, "the files in lib", |cx| {
        selected(cx) == ["lib/a.txt", "lib/b.txt"]
    });
    assert!(!main.join("a.txt").exists() && !main.join("b.txt").exists());
    assert_eq!(tabs(&mut cx), [main.join("lib/a.txt")]);
    editor.read_with(&cx, |e, cx| {
        assert!(e.is_dirty() && e.can_move());
        assert_eq!(e.text(cx).as_deref(), Some("typed\n"));
    });
    assert_eq!(
        fs::read_to_string(main.join("lib/a.txt")).unwrap(),
        "a.txt\n"
    );
    wait_for(&mut cx, "their old rows to go", |cx| {
        outline(cx)
            == [
                "lib",
                "  deep",
                "  a.txt",
                "  b.txt",
                "old",
                ".gitignore",
                "c.txt",
                "README.md",
            ]
    });

    // A taken name: said, and nothing moves, the free one neither.
    click("tree-row-c.txt", none, &mut cx);
    click("tree-row-README.md", shift, &mut cx);
    let old = row("tree-row-old", &mut cx);
    drag("tree-row-c.txt", old, &mut cx);
    wait_for(&mut cx, "the taken name", |cx| {
        workspace.read_with(cx, |w, _| {
            said(w).is_some_and(|s| s.contains("old already has c.txt"))
        })
    });
    assert!(main.join("c.txt").exists() && main.join("README.md").exists());
    assert_eq!(
        fs::read_to_string(main.join("old/c.txt")).unwrap(),
        "old/c.txt\n"
    );

    // Onto a file means its folder; where it is already, nothing happens.
    // Below the rows is the top. The row isn't one of those selected, so it
    // goes by itself.
    let on_file = row("tree-row-lib/a.txt", &mut cx);
    drag("tree-row-lib/b.txt", on_file, &mut cx);
    assert!(main.join("lib/b.txt").exists());
    let below = row("tree-row-README.md", &mut cx) + gpui::point(px(0.), px(60.));
    start_drag("tree-row-lib/b.txt", &mut cx);
    cx.simulate_mouse_move(below, MouseButton::Left, none);
    assert_eq!(
        tree.read_with(&cx, |t, _| t.drop_folder().map(Path::to_path_buf)),
        Some(PathBuf::new())
    );
    cx.simulate_mouse_up(below, MouseButton::Left, none);
    wait_for(&mut cx, "b.txt at the top", |cx| {
        selected(cx) == ["b.txt"] && !outline(cx).contains(&"  b.txt".to_string())
    });

    // A folder isn't taken by itself or what's in it. A closed one that's
    // held over opens.
    let deep = row("tree-row-lib/deep", &mut cx);
    start_drag("tree-row-lib", &mut cx);
    cx.simulate_mouse_move(deep, MouseButton::Left, none);
    assert!(tree.read_with(&cx, |t, _| t.drop_folder().is_none()));
    cx.simulate_mouse_up(deep, MouseButton::Left, none);
    start_drag("tree-row-b.txt", &mut cx);
    cx.simulate_mouse_move(deep, MouseButton::Left, none);
    wait_for(&mut cx, "deep to open", |cx| {
        outline(cx).contains(&"    x.txt".to_string())
    });

    // Another worktree shown meanwhile doesn't get them.
    let other = tree_of(&feat, &mut cx);
    let folder = row("tree-row-lib", &mut cx);
    cx.simulate_mouse_move(folder, MouseButton::Left, none);
    assert!(other.read_with(&cx, |t, _| t.drop_folder().is_none()));
    cx.simulate_mouse_up(folder, MouseButton::Left, none);
    cx.run_until_parked();
    assert!(main.join("b.txt").exists() && !feat.join("lib/b.txt").exists());

    // Delete asks once for them all, and a folder takes what's in it.
    tree_of(&main, &mut cx);
    click("tree-row-b.txt", none, &mut cx);
    click("tree-row-lib/deep/x.txt", cmd, &mut cx);
    click("tree-row-lib/deep", cmd, &mut cx);
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-backspace"
    } else {
        "delete"
    });
    let (title, detail) = cx.pending_prompt().unwrap();
    assert!(title.starts_with("Move 2 items to the "), "{title}");
    assert!(
        detail.contains("b.txt\n") && !detail.contains("x.txt"),
        "{detail}"
    );
    cx.simulate_prompt_answer(&format!("Move to {}", crate::file_ops::TRASH));
    wait_for(&mut cx, "them to go", |_| {
        !main.join("b.txt").exists() && !main.join("lib/deep").exists()
    });
    cx.run_until_parked();
    assert!(!cx.has_pending_prompt());
    // The clean tab of a deleted file closed; the one with edits is there.
    assert!(tabs(&mut cx).contains(&main.join("lib/a.txt")));
    assert!(!tabs(&mut cx).contains(&main.join("b.txt")));
}

/// A project of `files`, with its FILES panel shown.
fn files_panel(
    cx: &mut TestAppContext,
    files: &[String],
) -> (
    tempfile::TempDir,
    PathBuf,
    Entity<Workspace>,
    Entity<FileTree>,
    VisualTestContext,
) {
    let (dir, root) = repo();
    for file in files {
        let file = root.join(file);
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "text\n").unwrap();
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let tree = workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
        w.sessions[&main].tree.as_ref().unwrap().0.clone()
    });
    wait_for(&mut cx, "the tree", |cx| {
        tree.read_with(cx, |t, _| t.outline().contains(&"README.md".to_string()))
    });
    cx.run_until_parked();
    (dir, main, workspace, tree, cx)
}

/// Files go to the folder under the mouse when it's let go, however the
/// rows moved under it, and it's the row pressed that's dragged.
#[gpui::test]
async fn a_drop_goes_where_the_mouse_is(cx: &mut TestAppContext) {
    let files: Vec<String> = (0..100).map(|n| format!("d{n:02}/file")).collect();
    let (_dir, main, _workspace, tree, mut cx) = files_panel(cx, &files);
    let none = gpui::Modifiers::none();
    let row = |name: &str, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let selector: &'static str = Box::leak(format!("tree-row-{name}").into_boxed_str());
        cx.debug_bounds(selector)
    };
    let center = |name: &str, cx: &mut VisualTestContext| row(name, cx).expect(name).center();
    let nudge = gpui::point(px(8.), px(0.));
    let over = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        tree.read_with(cx, |t, _| t.drop_folder().map(Path::to_path_buf))
    };

    // Let go over another row than the last the mouse was seen on.
    let (from, near, far) = (
        center("d00", &mut cx),
        center("d02", &mut cx),
        center("d03", &mut cx),
    );
    cx.simulate_mouse_down(from, MouseButton::Left, none);
    cx.simulate_mouse_move(from + nudge, MouseButton::Left, none);
    cx.simulate_mouse_move(near, MouseButton::Left, none);
    assert_eq!(over(&mut cx), Some("d02".into()));
    cx.simulate_mouse_up(far, MouseButton::Left, none);
    wait_for(&mut cx, "d00 to move", |cx| {
        !main.join("d00").exists()
            && tree.read_with(cx, |t, _| {
                t.selected() == Some(Path::new("d03/d00")) && !t.outline().contains(&"d00".into())
            })
    });
    assert!(main.join("d03/d00/file").exists() && !main.join("d02/d00").exists());

    // Scrolled under a still mouse: the tint follows, and so do the files.
    let (from, at) = (center("d01", &mut cx), center("d06", &mut cx));
    cx.simulate_mouse_down(from, MouseButton::Left, none);
    cx.simulate_mouse_move(from + nudge, MouseButton::Left, none);
    cx.simulate_mouse_move(at, MouseButton::Left, none);
    assert_eq!(over(&mut cx), Some("d06".into()));
    cx.simulate_event(gpui::ScrollEvent {
        position: at,
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-110.))),
        ..Default::default()
    });
    assert_eq!(row("d11", &mut cx).map(|row| row.contains(&at)), Some(true));
    assert_eq!(over(&mut cx), Some("d11".into()));
    cx.simulate_mouse_up(at, MouseButton::Left, none);
    wait_for(&mut cx, "d01 to move", |_| !main.join("d01").exists());
    assert!(main.join("d11/d01/file").exists() && !main.join("d06/d01").exists());
    wait_for(&mut cx, "its row to go", |cx| {
        tree.read_with(cx, |t, _| {
            t.selected() == Some(Path::new("d11/d01")) && !t.outline().contains(&"d01".into())
        })
    });

    // A row that comes in above, between the press and the drag, isn't
    // dragged instead.
    let from = center("d13", &mut cx);
    cx.simulate_mouse_down(from, MouseButton::Left, none);
    fs::create_dir(main.join("d12b")).unwrap();
    tree.update(&mut cx, |t, cx| t.files_changed(&["d12b".into()], cx));
    wait_for(&mut cx, "the new row", |cx| {
        tree.read_with(cx, |t, _| t.outline().contains(&"d12b".into()))
    });
    cx.run_until_parked();
    cx.simulate_mouse_move(from + nudge, MouseButton::Left, none);
    let into = center("d16", &mut cx);
    cx.simulate_mouse_move(into, MouseButton::Left, none);
    cx.simulate_mouse_up(into, MouseButton::Left, none);
    wait_for(&mut cx, "a move", |_| {
        fs::read_dir(main.join("d16")).unwrap().count() == 2
    });
    assert!(main.join("d16/d13/file").exists());
    assert!(main.join("d12b").exists());
}

/// A click that slips onto the next row moves nothing, held there or not,
/// until the mouse has been far enough for a drag to be meant.
#[gpui::test]
async fn a_click_that_slips_moves_nothing(cx: &mut TestAppContext) {
    let files = ["one/file", "two/file", "a.txt"].map(String::from);
    let (_dir, main, _workspace, tree, mut cx) = files_panel(cx, &files);
    let none = gpui::Modifiers::none();
    let outline = |cx: &mut VisualTestContext| tree.read_with(cx, |t, _| t.outline());
    let up = |by: f32| gpui::point(px(0.), px(-by));
    // The middle of a row, and just inside its top edge.
    let row = |selector: &'static str, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).expect(selector);
        let edge = gpui::point(bounds.center().x, bounds.top() + px(1.));
        (bounds.center(), edge)
    };
    // A press, a move and a release with no frame drawn between them.
    let flick = |from, to, cx: &mut VisualTestContext| {
        let button = MouseButton::Left;
        let events = [
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position: from,
                button,
                click_count: 1,
                ..Default::default()
            }),
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: to,
                pressed_button: Some(button),
                ..Default::default()
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position: to,
                button,
                click_count: 1,
                ..Default::default()
            }),
        ];
        cx.update(|window, cx| {
            for event in events {
                window.dispatch_event(event, cx);
            }
        });
        cx.run_until_parked();
    };
    let before = outline(&mut cx);
    assert_eq!(before[..4], ["one", "two", ".gitignore", "a.txt"]);

    let (middle, edge) = row("tree-row-.gitignore", &mut cx);
    flick(edge, edge + up(3.), &mut cx);
    assert!(main.join(".gitignore").exists(), "a quick slip moved it");
    cx.simulate_mouse_down(edge, MouseButton::Left, none);
    cx.simulate_mouse_move(edge + up(3.), MouseButton::Left, none);
    cx.run_until_parked();
    assert!(cx.update(|_, cx| cx.has_active_drag()));
    assert!(tree.read_with(&cx, |t, _| t.drop_folder().is_none()));
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert_eq!(outline(&mut cx), before);
    cx.simulate_mouse_up(edge + up(3.), MouseButton::Left, none);
    cx.run_until_parked();
    assert!(main.join(".gitignore").exists(), "a slip moved the file");

    // From the middle of a row to just inside the next is meant, however
    // quick it is.
    flick(middle, middle + up(12.), &mut cx);
    wait_for(&mut cx, "it to move", |cx| {
        outline(cx)[..5] == ["one", "two", "  .gitignore", "  file", "a.txt"]
    });
    assert!(main.join("two/.gitignore").exists());

    // So is coming back to the next row from further away.
    let (_, edge) = row("tree-row-a.txt", &mut cx);
    cx.simulate_mouse_down(edge, MouseButton::Left, none);
    cx.simulate_mouse_move(edge + up(-4.), MouseButton::Left, none);
    cx.simulate_mouse_move(edge + up(-40.), MouseButton::Left, none);
    cx.simulate_mouse_move(edge + up(3.), MouseButton::Left, none);
    cx.simulate_mouse_up(edge + up(3.), MouseButton::Left, none);
    wait_for(&mut cx, "a.txt to move", |_| {
        main.join("two/a.txt").exists()
    });
}

/// Escape ends a drag of files wherever the keyboard is. Nothing moves when
/// the button is let go, and that's no click.
#[gpui::test]
async fn escape_ends_a_drag_of_files(cx: &mut TestAppContext) {
    let files = ["one/file", "two/file", "a.txt"].map(String::from);
    let (_dir, main, workspace, tree, mut cx) = files_panel(cx, &files);
    let none = gpui::Modifiers::none();
    let left = MouseButton::Left;
    let nudge = gpui::point(px(0.), px(4.));
    let outline = |cx: &mut VisualTestContext| tree.read_with(cx, |t, _| t.outline());
    let before = outline(&mut cx);
    cx.run_until_parked();
    let [from, folder] = ["tree-row-a.txt", "tree-row-two"]
        .map(|selector| cx.debug_bounds(selector).expect(selector).center());
    let drag = |cx: &mut VisualTestContext| {
        cx.simulate_mouse_down(from, left, none);
        cx.simulate_mouse_move(from + nudge, left, none);
        cx.simulate_mouse_move(folder, left, none);
        cx.run_until_parked();
    };
    let over = |cx: &mut VisualTestContext| {
        tree.read_with(cx, |t, _| t.drop_folder().map(Path::to_path_buf))
    };
    for elsewhere in [false, true] {
        drag(&mut cx);
        assert_eq!(over(&mut cx), Some("two".into()));
        if elsewhere {
            cx.update(|window, cx| window.blur(cx));
        }
        cx.simulate_keystrokes("escape");
        assert!(!cx.update(|_, cx| cx.has_active_drag()), "still dragging");
        assert_eq!(over(&mut cx), None);
        // Still held, it isn't dragged again, and the folder stays closed.
        for at in [from, from + nudge, folder] {
            cx.simulate_mouse_move(at, left, none);
        }
        assert!(!cx.update(|_, cx| cx.has_active_drag()));
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.simulate_mouse_up(folder, left, none);
        cx.run_until_parked();
        assert!(main.join("a.txt").exists());
        assert_eq!(outline(&mut cx), before);
    }
    // Let go on the row it began on, which would open it if it was a click.
    drag(&mut cx);
    cx.simulate_keystrokes("escape");
    cx.simulate_mouse_up(from, left, none);
    cx.run_until_parked();
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.sessions[&main].editors().count(), 0)
    });

    // Nor does a click on the way move anything: of another button, or of
    // the same one, if the system never said it was let go.
    for button in [MouseButton::Middle, left] {
        drag(&mut cx);
        cx.simulate_mouse_down(folder, button, none);
        cx.simulate_mouse_up(folder, button, none);
        cx.simulate_mouse_up(folder, left, none);
        cx.run_until_parked();
        assert!(main.join("a.txt").exists(), "{button:?} moved it");
    }

    // With nothing dragged, Escape is the name field's again.
    tree.update_in(&mut cx, |t, window, cx| {
        t.select(Some("a.txt"));
        t.start_rename(window, cx)
    });
    cx.run_until_parked();
    assert!(tree.read_with(&cx, |t, cx| t.editing(cx)).is_some());
    cx.simulate_keystrokes("escape");
    assert!(tree.read_with(&cx, |t, cx| t.editing(cx)).is_none());
}

/// A right click on one of the folders selected keeps them all, and is
/// where the menu's New File and Paste put things.
#[gpui::test]
async fn a_right_click_picks_the_folder_among_those_selected(cx: &mut TestAppContext) {
    let files: Vec<String> = (1..=5).map(|n| format!("f{n}/file")).collect();
    let (_dir, _main, _workspace, tree, mut cx) = files_panel(cx, &files);
    let none = gpui::Modifiers::none();
    let cmd = cx.update(|_, cx| gpui::Modifiers::secondary_key(cx));
    let click = |selector, button, modifiers, cx: &mut VisualTestContext| {
        cx.run_until_parked();
        let at = cx.debug_bounds(selector).expect(selector).center();
        cx.simulate_mouse_down(at, button, modifiers);
        cx.simulate_mouse_up(at, button, modifiers);
        cx.run_until_parked();
    };
    let state = |cx: &mut VisualTestContext| {
        tree.read_with(cx, |t, _| {
            let all = t.all_selected();
            let all: Vec<String> = all.iter().map(|p| p.display().to_string()).collect();
            (all.join(" "), t.target_folder().display().to_string())
        })
    };
    let is = |all: &str, target: &str| (all.to_string(), target.to_string());
    click("tree-row-f1", MouseButton::Left, cmd, &mut cx);
    click("tree-row-f3", MouseButton::Left, cmd, &mut cx);
    assert_eq!(state(&mut cx), is("f1 f3", "f3"));
    click("tree-row-f1", MouseButton::Right, none, &mut cx);
    assert_eq!(state(&mut cx), is("f1 f3", "f1"));
    // A range still starts where it would have without the menu.
    cx.simulate_keystrokes("escape");
    click(
        "tree-row-f4",
        MouseButton::Left,
        gpui::Modifiers::shift(),
        &mut cx,
    );
    assert_eq!(state(&mut cx), is("f3 f4", "f4"));
    // One that isn't selected is selected by itself.
    click("tree-row-f2", MouseButton::Right, none, &mut cx);
    assert_eq!(state(&mut cx), is("f2", "f2"));
}

/// A tab opened through a linked folder goes along when its file moves or
/// is renamed by its real path, so saving doesn't bring the old one back.
/// Moving the link itself leaves tabs of what it points to alone.
#[cfg(unix)]
#[gpui::test]
async fn tabs_opened_through_a_link_follow_their_file(cx: &mut TestAppContext) {
    let files = ["src/a.txt", "src/b.txt", "dest/x"].map(String::from);
    let (_dir, main, workspace, _tree, mut cx) = files_panel(cx, &files);
    std::os::unix::fs::symlink(main.join("src"), main.join("alias")).unwrap();
    let open_dirty = |file: &str, cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| {
            w.open_file(&main, Path::new(file), window, cx)
        });
        let editor = workspace.read_with(cx, |w, _| {
            w.sessions[&main].editors().last().unwrap().clone()
        });
        wait_for(cx, "the text", |cx| {
            editor.read_with(cx, |e, _| e.state().is_some())
        });
        let state = editor.read_with(cx, |e, _| e.state().unwrap());
        cx.update(|window, cx| {
            state.update(cx, |state, cx| {
                state.replace_all("typed\n".to_string(), window, cx);
            })
        });
        editor
    };
    let saved = |editor: &Entity<FileEditor>, cx: &mut VisualTestContext| {
        editor.update(cx, |e, cx| e.save(cx).detach());
        wait_for(cx, "the save", |cx| {
            editor.read_with(cx, |e, _| !e.is_dirty())
        });
    };

    // Moved.
    let a = open_dirty("alias/a.txt", &mut cx);
    workspace.update(&mut cx, |w, cx| {
        w.move_files(main.clone(), vec!["src/a.txt".into()], "dest".into(), cx)
    });
    wait_for(&mut cx, "a.txt to move", |cx| {
        main.join("dest/a.txt").exists() && a.read_with(cx, |e, _| e.can_move())
    });
    assert_eq!(
        a.read_with(&cx, |e, _| e.path().to_path_buf()),
        main.join("dest/a.txt")
    );
    saved(&a, &mut cx);
    assert!(!main.join("src/a.txt").exists());
    assert_eq!(
        fs::read_to_string(main.join("dest/a.txt")).unwrap(),
        "typed\n"
    );

    // Renamed.
    let b = open_dirty("alias/b.txt", &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        let action = NameAction::Rename("src/b.txt".into());
        w.apply_name(main.clone(), action, "src/c.txt".into(), window, cx)
    });
    wait_for(&mut cx, "b.txt to be renamed", |cx| {
        main.join("src/c.txt").exists() && b.read_with(cx, |e, _| e.can_move())
    });
    assert_eq!(
        b.read_with(&cx, |e, _| e.path().to_path_buf()),
        main.join("src/c.txt")
    );
    saved(&b, &mut cx);
    assert!(!main.join("src/b.txt").exists());

    // The link moves; what it points to stays, and so does its tab.
    workspace.update(&mut cx, |w, cx| {
        w.move_files(main.clone(), vec!["alias".into()], "dest".into(), cx)
    });
    wait_for(&mut cx, "the link to move", |_| {
        fs::symlink_metadata(main.join("dest/alias")).is_ok()
    });
    cx.run_until_parked();
    assert_eq!(
        b.read_with(&cx, |e, _| e.path().to_path_buf()),
        main.join("src/c.txt")
    );
}

#[gpui::test]
async fn history_shows_a_page_at_a_time_and_follows_commits(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    for n in 2..=14 {
        run_git(
            &root,
            &[
                "commit",
                "-q",
                "--allow-empty",
                "-m",
                &format!("commit {n}"),
            ],
        );
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let subjects = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let history = &w.sessions[&main].history;
            let subjects: Vec<String> = history.commits.iter().map(|c| c.subject.clone()).collect();
            (subjects, history.more())
        })
    };
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::History, window, cx);
    });
    wait_for(&mut cx, "the first page", |cx| subjects(cx).0.len() == 10);
    let (first, more) = subjects(&mut cx);
    assert_eq!(first[0], "commit 14");
    assert!(more);

    workspace.update(&mut cx, |w, cx| w.more_history(&main, cx));
    wait_for(&mut cx, "the last page", |cx| subjects(cx).0.len() == 14);
    let (all, more) = subjects(&mut cx);
    assert_eq!(all.last().map(String::as_str), Some("first"));
    assert!(!more, "no more after the first commit");

    // An agent commits: the list follows, keeping every page shown.
    run_git(
        &root,
        &["commit", "-q", "--allow-empty", "-m", "by an agent"],
    );
    wait_for(&mut cx, "the new commit", |cx| {
        subjects(cx).0.first().map(String::as_str) == Some("by an agent")
    });
    assert_eq!(subjects(&mut cx).0.len(), 15);

    // A line under what its base doesn't have, which follows the base too.
    let line = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| w.sessions[&main].history.line())
    };
    assert_eq!(line(&mut cx), None);
    run_git(&root, &["branch", "-q", "old", "HEAD~2"]);
    workspace.update(&mut cx, |w, cx| {
        w.config.project_mut(&root).unwrap().base_branch = Some("refs/heads/old".into());
        w.refresh_project(&root, cx);
    });
    wait_for(&mut cx, "the line", |cx| {
        line(cx) == Some((2, "old".into()))
    });
    run_git(&root, &["branch", "-qf", "old", "HEAD~1"]);
    wait_for(&mut cx, "the line to move", |cx| {
        line(cx) == Some((1, "old".into()))
    });
    assert_eq!(subjects(&mut cx).0.len(), 15);
}

/// A project with its main worktree shown and the Changes panel open, for
/// the commit tests. Git's identity is the repository's own, so commits
/// made by the app work without a global one.
fn commit_setup(
    cx: &mut TestAppContext,
) -> (
    tempfile::TempDir,
    PathBuf,
    Entity<Workspace>,
    PathBuf,
    VisualTestContext,
) {
    let (dir, root) = repo();
    run_git(&root, &["config", "user.name", "Test"]);
    run_git(&root, &["config", "user.email", "test@example.invalid"]);
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    wait_for(&mut cx, "the box", |cx| {
        workspace.read_with(cx, |w, _| {
            w.sessions
                .get(&main)
                .is_some_and(|s| s.commit_box.is_some())
        })
    });
    (dir, root, workspace, main, cx)
}

/// Types into the worktree's commit box, then presses Cmd-Enter.
fn type_and_commit(
    workspace: &Entity<Workspace>,
    worktree: &Path,
    keys: &str,
    cx: &mut VisualTestContext,
) {
    workspace.update_in(cx, |w, window, cx| {
        let (state, _) = w.sessions[worktree].commit_box.as_ref().unwrap();
        let focus = state.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
    });
    if !keys.is_empty() {
        cx.simulate_keystrokes(keys);
    }
    cx.simulate_keystrokes(if cfg!(target_os = "macos") {
        "cmd-enter"
    } else {
        "ctrl-enter"
    });
}

fn box_text(workspace: &Entity<Workspace>, worktree: &Path, cx: &mut VisualTestContext) -> String {
    workspace.read_with(cx, |w, cx| {
        let (state, _) = w.sessions[worktree].commit_box.as_ref().unwrap();
        state.read(cx).value().to_string()
    })
}

/// Reads the worktree's changes now, not when the watcher gets to it.
fn reread(workspace: &Entity<Workspace>, worktree: &Path, cx: &mut VisualTestContext) {
    workspace.update(cx, |w, cx| w.load_diff(worktree, cx));
}

#[cfg(unix)]
fn install_hook(root: &Path, name: &str, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let hook = root.join(".git/hooks").join(name);
    fs::write(&hook, script).unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
    hook
}

#[cfg(unix)]
#[gpui::test]
async fn commits_from_the_changes_panel(cx: &mut TestAppContext) {
    let (_dir, root, workspace, main, mut cx) = commit_setup(cx);
    let staged =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.sessions[&main].local.staged);
    let last_message = || {
        run_git_output(&root, &["log", "-1", "--format=%B"])
            .trim()
            .to_string()
    };

    // Nothing staged: Commit does nothing, and the message stays.
    type_and_commit(
        &workspace,
        &main,
        "f i x space i t shift-enter shift-enter b o d y",
        &mut cx,
    );
    cx.run_until_parked();
    assert_eq!(box_text(&workspace, &main, &mut cx), "fix it\n\nbody");

    fs::write(root.join("notes.txt"), "hi\n").unwrap();
    run_git(&root, &["add", "notes.txt"]);
    reread(&workspace, &main, &mut cx);
    wait_for(&mut cx, "the staged file", |cx| staged(cx) == 1);
    type_and_commit(&workspace, &main, "", &mut cx);
    wait_for(&mut cx, "the commit", |_| {
        last_message() == "fix it\n\nbody"
    });
    wait_for(&mut cx, "the box to clear and the list to empty", |cx| {
        box_text(&workspace, &main, cx).is_empty() && staged(cx) == 0
    });

    // A hook refuses the next one: the message stays, and the notice says
    // why and offers the same commit as a command for a terminal.
    let hook = install_hook(
        &root,
        "pre-commit",
        "#!/bin/sh\necho 'lint failed' >&2\nexit 1\n",
    );
    fs::write(root.join("notes.txt"), "hi again\n").unwrap();
    run_git(&root, &["add", "notes.txt"]);
    reread(&workspace, &main, &mut cx);
    wait_for(&mut cx, "the staged change", |cx| staged(cx) == 1);
    type_and_commit(&workspace, &main, "i t ' s space f i n e", &mut cx);
    wait_for(&mut cx, "the refusal", |cx| {
        workspace.read_with(cx, |w, _| {
            w.notice.is_some() && !w.sessions[&main].committing
        })
    });
    let (text, command) = workspace.read_with(&cx, |w, _| {
        let notice = w.notice.as_ref().unwrap();
        (
            notice.text.to_string(),
            notice.command.clone().unwrap().to_string(),
        )
    });
    assert!(text.contains("lint failed"), "{text}");
    assert_eq!(box_text(&workspace, &main, &mut cx), "it's fine");
    // The command commits the same message, once the hook lets it.
    fs::remove_file(&hook).unwrap();
    let ran = std::process::Command::new("sh")
        .arg("-c")
        .arg(&command)
        .output()
        .unwrap();
    assert!(
        ran.status.success(),
        "{}",
        String::from_utf8_lossy(&ran.stderr)
    );
    assert_eq!(last_message(), "it's fine");
}

/// What's staged while a commit's hooks run waits for it: Git doesn't
/// lock the index during `pre-commit`, so a `git add` beside it goes into
/// the commit. Tests run background work one task at a time, so the two
/// can't overlap here; what's checked is that the stage waits in the queue.
#[gpui::test]
async fn staging_waits_for_a_commit_under_way(cx: &mut TestAppContext) {
    let (_dir, root, workspace, main, mut cx) = commit_setup(cx);
    fs::write(root.join("first.txt"), "1\n").unwrap();
    fs::write(root.join("second.txt"), "2\n").unwrap();
    run_git(&root, &["add", "first.txt"]);
    reread(&workspace, &main, &mut cx);
    wait_for(&mut cx, "first.txt staged", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&main].local.staged == 1)
    });
    // Commit, then stage the second file straight after.
    workspace.update_in(&mut cx, |w, window, cx| {
        let (state, _) = w.sessions[&main].commit_box.as_ref().unwrap();
        state.update(cx, |state, cx| state.set_value("first", window, cx));
        w.commit(&main, window, cx);
        w.act(
            &main,
            scm_panel::Part::Unstaged,
            scm_panel::Target::File("second.txt".into()),
            scm_panel::Verb::Stage,
            window,
            cx,
        );
        let scm = &w.sessions[&main].scm;
        assert!(scm.running, "the commit is under way");
        assert_eq!(scm.queued(), 1, "the stage waits for it");
    });
    wait_for(&mut cx, "the commit", |_| {
        run_git_output(&root, &["log", "-1", "--format=%s"]).trim() == "first"
    });
    let committed = run_git_output(&root, &["show", "--name-only", "--format=", "HEAD"]);
    assert_eq!(committed.trim(), "first.txt");
    wait_for(&mut cx, "second.txt staged after", |_| {
        run_git_output(&root, &["diff", "--cached", "--name-only"]).trim() == "second.txt"
    });
}

/// A merge with nothing to stage still commits, which finishes it.
#[gpui::test]
async fn commit_finishes_a_merge_with_nothing_staged(cx: &mut TestAppContext) {
    let (_dir, root, workspace, main, mut cx) = commit_setup(cx);
    run_git(&root, &["checkout", "-qb", "side"]);
    run_git(&root, &["commit", "-q", "--allow-empty", "-m", "on side"]);
    run_git(&root, &["checkout", "-q", "main"]);
    run_git(&root, &["merge", "-q", "-s", "ours", "--no-commit", "side"]);
    reread(&workspace, &main, &mut cx);
    wait_for(&mut cx, "the merge", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&main].scm.status.merging)
    });
    type_and_commit(&workspace, &main, "m e r g e space s i d e", &mut cx);
    wait_for(&mut cx, "the merge commit", |_| {
        run_git_output(&root, &["log", "-1", "--format=%s %p"]).starts_with("merge side ")
    });
    let parents = run_git_output(&root, &["log", "-1", "--format=%p"]);
    assert_eq!(parents.split_whitespace().count(), 2);
}

#[gpui::test]
async fn another_copys_projects_show_up_here(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (_other_dir, other) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    // A tab open in the first project.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_file(&worktree, Path::new("README.md"), window, cx);
    });
    cx.run_until_parked();

    // Another copy of Heatblast adds a project.
    let theirs = |change: &dyn Fn(&mut Config)| {
        let base = Config::load(&config_path).unwrap();
        let mut config = base.clone();
        change(&mut config);
        config.save_merged(&base, &config_path, None).unwrap();
    };
    theirs(&|c| c.projects.push(ProjectConfig::new(other.clone())));
    // Saving anything here takes it in.
    cx.dispatch_action(ToggleLeftSidebar);
    wait_for(&mut cx, "their project", |cx| {
        workspace.read_with(cx, |w, _| w.project(&other).is_some_and(|p| p.loaded))
    });

    // They remove both. The one with a tab open here stays, here and in
    // the file; the other goes.
    theirs(&|c| c.projects.clear());
    cx.dispatch_action(ToggleLeftSidebar);
    wait_for(&mut cx, "their removal", |cx| {
        workspace.read_with(cx, |w, _| w.project(&other).is_none())
    });
    cx.run_until_parked();
    assert!(workspace.read_with(&cx, |w, _| w.project(&root).is_some()));
    let saved = Config::load(&config_path).unwrap();
    let saved: Vec<_> = saved.projects.iter().map(|p| p.path.clone()).collect();
    assert_eq!(saved, [root]);
}

#[test]
fn tabs_move_and_close_like_other_editors() {
    // Indices only, so one kind of tab stands for any.
    let mut session = Session::new();
    for _ in 0..4 {
        session.items.push(Item::Since);
    }
    session.active = 1;
    // Dragging the shown tab keeps it shown.
    session.move_item(1, 3);
    assert_eq!(session.active, 3);
    // Moving another past it shifts it.
    session.move_item(0, 3);
    assert_eq!(session.active, 2);
    session.move_item(3, 0);
    assert_eq!(session.active, 3);
    // Out of range does nothing.
    session.move_item(9, 0);
    assert_eq!(session.active, 3);

    // Closing the shown tab shows the next one, or the new last.
    session.active = 1;
    session.remove(1);
    assert_eq!((session.items.len(), session.active), (3, 1));
    session.active = 2;
    session.remove(2);
    assert_eq!((session.items.len(), session.active), (2, 1));
    // Closing one to its left keeps the same tab shown.
    session.remove(0);
    assert_eq!((session.items.len(), session.active), (1, 0));
    session.remove(0);
    assert!(session.items.is_empty());
    // A new tab goes after the shown one.
    session.items = vec![Item::Since, Item::Local];
    session.active = 0;
    assert_eq!(session.insert(Item::Since), 1);
}

/// Find in Files with the real keys: Cmd-Shift-F shows the Search panel
/// with its field ready, what's typed is found in the worktree's files
/// (not ignored ones), the options narrow it, and opening a line selects
/// the match in an editor tab.
#[gpui::test]
async fn find_in_files(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(
        root.join("src/lib.rs"),
        "fn one() {}\n\n    let needle = 1;\nNeedle();\n",
    )
    .unwrap();
    fs::write(root.join("notes.md"), "a needle here\n").unwrap();
    // Ignored, so not searched.
    fs::write(root.join(".env"), "needle=secret\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    if cfg!(target_os = "macos") {
        cx.simulate_keystrokes("cmd-shift-f");
    } else {
        cx.simulate_keystrokes("ctrl-shift-f");
    }
    let panel = workspace.read_with(&cx, |w, _| {
        assert_eq!(w.config.layout.panel, Panel::Search);
        w.sessions[&worktree]
            .find
            .as_ref()
            .map(|(p, _)| p.clone())
            .unwrap()
    });
    cx.simulate_keystrokes("n e e d l e");
    let found = |cx: &mut VisualTestContext| {
        wait_for(cx, "the search", |cx| {
            panel.read_with(cx, |p, _| !p.is_searching())
        });
        panel.read_with(cx, |p, _| {
            p.found()
                .map(|f| {
                    f.files
                        .iter()
                        .map(|file| (file.path.to_string_lossy().into_owned(), file.hits.len()))
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    };
    assert_eq!(
        found(&mut cx),
        [("notes.md".to_string(), 1), ("src/lib.rs".to_string(), 2)]
    );
    panel.update(&mut cx, |p, cx| p.set_options(true, false, false, cx));
    assert_eq!(
        found(&mut cx),
        [("notes.md".to_string(), 1), ("src/lib.rs".to_string(), 1)]
    );
    panel.update(&mut cx, |p, cx| p.set_options(false, false, true, cx));
    cx.simulate_keystrokes("(");
    wait_for(&mut cx, "the error", |cx| {
        panel.read_with(cx, |p, _| p.error().is_some())
    });
    cx.simulate_keystrokes("backspace");
    panel.update(&mut cx, |p, cx| p.set_options(false, false, false, cx));
    found(&mut cx);
    // Files to include and exclude narrow the files searched.
    panel.update(&mut cx, |p, cx| p.set_files("*.md", "", cx));
    assert_eq!(found(&mut cx), [("notes.md".to_string(), 1)]);
    panel.update(&mut cx, |p, cx| p.set_files("", "notes.md", cx));
    assert_eq!(found(&mut cx), [("src/lib.rs".to_string(), 2)]);
    panel.update(&mut cx, |p, cx| p.set_files("src/[", "", cx));
    wait_for(&mut cx, "the error", |cx| {
        panel.read_with(cx, |p, _| p.error().is_some())
    });
    panel.update(&mut cx, |p, cx| p.set_files("", "", cx));
    found(&mut cx);

    // The second line found: `let needle` in src/lib.rs, line 3.
    panel.update(&mut cx, |p, cx| p.open_nth(1, cx));
    cx.run_until_parked();
    let editor = workspace.read_with(&cx, |w, cx| {
        let session = &w.sessions[&worktree];
        match session.active_item() {
            Some(Item::Editor(editor)) => {
                assert!(editor.read(cx).path().ends_with("src/lib.rs"));
                editor.clone()
            }
            _ => panic!("an editor tab"),
        }
    });
    wait_for(&mut cx, "the text", |cx| {
        editor.read_with(cx, |e, _| e.state().is_some())
    });
    let selected = editor.read_with(&cx, |e, cx| {
        let state = e.state().unwrap();
        let state = state.read(cx);
        let range = state.selections()[0].0.clone();
        state.text().slice(range).to_string()
    });
    assert_eq!(selected, "needle");
}

/// Find in a terminal, with the real keys: Cmd-F opens it, what's typed
/// goes to the field and not the shell, Enter goes up and Shift-Enter
/// down, and Esc gives the keyboard back.
#[gpui::test]
async fn find_in_a_terminal(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_terminal(&worktree, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    // One at a time, each at a prompt, so the shell doesn't echo keys typed
    // ahead.
    wait_for(&mut cx, "the prompt", |cx| {
        !screen(&terminal, cx).trim().is_empty()
    });
    for n in 1..=3 {
        cx.simulate_keystrokes(&format!("e c h o space f o u n d - {n} enter"));
        wait_for(&mut cx, "the line", |cx| {
            screen(&terminal, cx)
                .lines()
                .any(|l| l == format!("found-{n}"))
        });
    }
    // A line long enough to wrap in the narrower window below, moving what
    // comes before it up.
    let long = "x".repeat(60);
    cx.simulate_keystrokes(&format!("e c h o space {} enter", "x ".repeat(60).trim()));
    wait_for(&mut cx, "the long line", |cx| {
        screen(&terminal, cx).lines().any(|l| l == long)
    });
    let status = |cx: &mut VisualTestContext| terminal.read_with(cx, |t, cx| t.find_status(cx));
    if cfg!(target_os = "macos") {
        cx.simulate_keystrokes("cmd-f");
    } else {
        cx.simulate_keystrokes("ctrl-shift-f");
    }
    assert_eq!(status(&mut cx), Some((String::new(), 0, None)));
    cx.simulate_keystrokes("f o u n d -");
    // Three commands, and the three lines they printed.
    let (text, count, current) = status(&mut cx).unwrap();
    assert_eq!(text, "found-");
    assert_eq!(count, 6, "{}", screen(&terminal, &mut cx));
    assert_eq!(current, Some(5), "the newest on screen");
    // Typed into the field, not the shell.
    assert!(
        !screen(&terminal, &mut cx)
            .lines()
            .last()
            .unwrap_or_default()
            .contains("found-")
    );
    cx.simulate_keystrokes("enter");
    assert_eq!(status(&mut cx).unwrap().2, Some(4), "up");
    cx.simulate_keystrokes("shift-enter shift-enter");
    assert_eq!(status(&mut cx).unwrap().2, Some(0), "down, wrapping");
    cx.simulate_keystrokes("2");
    assert_eq!(status(&mut cx).unwrap().1, 2);
    // A narrower window wraps the long line, moving the matches: they're
    // found again where they are, with no output to prompt it.
    let (before, _) = terminal.read_with(&cx, |t, cx| t.find_matches(cx));
    cx.simulate_resize(gpui::size(px(800.), px(700.)));
    wait_for(&mut cx, "the matches where the text is now", |cx| {
        let (after, current) = terminal.read_with(cx, |t, cx| t.find_matches(cx));
        after != before && current
    });
    cx.simulate_keystrokes("escape");
    assert_eq!(status(&mut cx), None);
    let focused = cx.update(|window, app| terminal.read(app).focus_handle(app).is_focused(window));
    assert!(focused, "the terminal has the keyboard again");
    // Cmd-Shift-F in a terminal is Find in Files, not this.
    if cfg!(target_os = "macos") {
        cx.simulate_keystrokes("cmd-shift-f");
        assert_eq!(status(&mut cx), None);
        workspace.read_with(&cx, |w, _| assert_eq!(w.config.layout.panel, Panel::Search));
    }
}

/// A crash soon after a terminal opens, before the periodic save: it's
/// saved as it opens, so it comes back after the restart with its history.
#[gpui::test]
async fn a_new_terminal_survives_a_crash_with_its_history(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut first) = open(cx, config_path.clone());
    let workspace = window.root(&mut first).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut first);
    workspace.update_in(&mut first, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_terminal(&worktree, window, cx);
    });
    wait_for(&mut first, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut first).remove(0);
    let id = terminal.read_with(&first, |t, _| t.history_id().unwrap().to_string());
    // What its shell wrote, whatever the shell.
    let history_folder = crate::terminal::shell_history::folder(&config_path);
    fs::write(history_folder.join(&id), "echo typed\n").unwrap();
    let file = workspace.read_with(&first, |w, _| {
        crate::saved_terminals::file(w.saves.folder(), &worktree)
    });
    wait_for(&mut first, "the save", |_| {
        fs::read_to_string(&file).is_ok_and(|text| text.contains(&id))
    });
    // The crash: no save at quit.
    first.update(|window, _| window.remove_window());
    drop((terminal, workspace));
    first.run_until_parked();

    let (window, mut second) = open(cx, config_path);
    let workspace = window.root(&mut second).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut second);
    workspace.update_in(&mut second, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    wait_for(&mut second, "the restored terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut second).remove(0);
    assert_eq!(
        terminal.read_with(&second, |t, _| t.history_id().map(String::from)),
        Some(id.clone())
    );
    second.run_until_parked();
    assert_eq!(
        fs::read_to_string(history_folder.join(&id)).unwrap(),
        "echo typed\n"
    );
}

/// A new terminal starts in the background, and one whose worktree goes
/// meanwhile gets no tab.
#[gpui::test]
async fn a_new_terminal_starts_in_the_background(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_terminal(&worktree, window, cx);
        // Not there yet: the shell is still starting.
        assert!(
            w.sessions
                .get(&worktree)
                .is_none_or(|s| s.terminals().next().is_none())
        );
        w.forget_worktree(&worktree, cx);
    });
    cx.run_until_parked();
    workspace.read_with(&cx, |w, _| assert!(!w.sessions.contains_key(&worktree)));
}

#[gpui::test]
async fn sidebars_close_give_their_room_and_are_remembered(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_terminal(&worktree, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    let columns = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        terminal.read_with(cx, |t, _| t.grid_size().0)
    };
    let open_cols = columns(&mut cx);
    assert!(open_cols > 2);

    cx.dispatch_action(ToggleLeftSidebar);
    cx.dispatch_action(ToggleRightSidebar);
    let layout = workspace.read_with(&cx, |w, _| w.config.layout);
    assert!(!layout.left.open && !layout.right.open);
    // The terminal takes the room, about 500 pixels' worth of columns.
    let closed_cols = columns(&mut cx);
    assert!(closed_cols > open_cols + 40, "{open_cols} → {closed_cols}");
    assert_eq!(Config::load(&config_path).unwrap().layout, layout);

    cx.dispatch_action(ToggleLeftSidebar);
    assert!(workspace.read_with(&cx, |w, _| w.config.layout.left.open));
    assert!(Config::load(&config_path).unwrap().layout.left.open);
}

#[test]
fn bare_locked_and_vanished_worktrees_load_without_errors() {
    let (dir, repo) = repo();
    // A bare repository with worktrees made from it, a common setup for
    // working in worktrees only.
    let bare = dir.path().join("bare.git");
    run_git(
        dir.path(),
        &[
            "clone",
            "-q",
            "--bare",
            repo.to_str().unwrap(),
            bare.to_str().unwrap(),
        ],
    );
    let work = dir.path().join("work");
    run_git(
        &bare,
        &["worktree", "add", "-q", work.to_str().unwrap(), "main"],
    );
    assert_eq!(
        git::main_worktree(&work).unwrap(),
        bare.canonicalize().unwrap()
    );
    let state = load_project(&bare, None, Origin::default(), &mut git::Reflogs::default()).unwrap();
    assert_eq!(state.base.as_deref(), Some("main"));
    let paths: Vec<_> = state
        .worktrees
        .iter()
        .map(|w| w.path.canonicalize().unwrap())
        .collect();
    assert_eq!(paths, [work.canonicalize().unwrap()]);
    fs::write(work.join("new.txt"), "x").unwrap();
    let loaded = load_worktree(&work, state.base.clone(), None, false);
    assert_eq!(loaded.files.unwrap().unwrap().len(), 1);

    // Locked, and deleted by hand.
    let locked = git::tests::worktree_path(&repo, "locked");
    git::add_worktree(&repo, &locked, "locked", Some("main")).unwrap();
    run_git(
        &repo,
        &[
            "worktree",
            "lock",
            "--reason",
            "on a USB disk",
            locked.to_str().unwrap(),
        ],
    );
    let gone = git::tests::worktree_path(&repo, "gone");
    git::add_worktree(&repo, &gone, "gone", Some("main")).unwrap();
    fs::remove_dir_all(&gone).unwrap();
    let state = load_project(&repo, None, Origin::default(), &mut git::Reflogs::default()).unwrap();
    let find = |name: &str| {
        state
            .worktrees
            .iter()
            .find(|w| w.branch.as_deref() == Some(name))
            .unwrap()
    };
    assert_eq!(find("locked").locked.as_deref(), Some("on a USB disk"));
    assert!(!find("locked").prunable);
    assert!(find("gone").prunable);
    // Asking about a vanished one is an error with Git's own words, not a
    // crash.
    let error = load_worktree(&find("gone").path, Some("main".into()), None, false)
        .files
        .unwrap()
        .unwrap_err();
    assert!(!format!("{error:#}").is_empty());
    // And it can still be removed.
    git::remove_worktree(&repo, &find("gone").path, false).unwrap();
    assert_eq!(
        load_project(&repo, None, Origin::default(), &mut git::Reflogs::default())
            .unwrap()
            .worktrees
            .len(),
        2
    );
}

/// Sidebars kept their width as the window narrowed, until the terminal
/// between them was cut off.
#[test]
fn sidebars_give_way_as_the_window_narrows() {
    let side = |open, width| Sidebar { open, width };
    let (left, right) = (side(true, 264.), side(true, 280.));
    assert_eq!(
        shown_widths(left, right, 1200., CENTRE_MIN_WIDTH),
        (264., 280.)
    );
    // The window at its smallest: the centre still has its room.
    let (a, b) = shown_widths(left, right, 720., CENTRE_MIN_WIDTH);
    assert!(a + b + CENTRE_MIN_WIDTH <= 720., "{a} {b}");
    assert!(
        a >= Sidebar::MIN_WIDTH && b >= Sidebar::MIN_WIDTH,
        "{a} {b}"
    );
    let (a, b) = shown_widths(side(true, 600.), side(true, 180.), 1000., CENTRE_MIN_WIDTH);
    assert_eq!((a, b), (500., 180.));
    // A closed one takes no room, and neither goes below its least.
    assert_eq!(
        shown_widths(side(true, 300.), side(false, 600.), 720., CENTRE_MIN_WIDTH),
        (300., 600.)
    );
    assert_eq!(
        shown_widths(left, right, 100., CENTRE_MIN_WIDTH),
        (180., 180.)
    );
}

#[test]
fn sidebars_keep_within_limits_and_leave_the_centre_room() {
    assert_eq!(
        sidebar_width(300., 1600., Some(240.), CENTRE_MIN_WIDTH),
        300.
    );
    assert_eq!(
        sidebar_width(20., 1600., None, CENTRE_MIN_WIDTH),
        Sidebar::MIN_WIDTH
    );
    assert_eq!(
        sidebar_width(5000., 3000., None, CENTRE_MIN_WIDTH),
        Sidebar::MAX_WIDTH
    );
    // 1000 wide with the other at 240: the centre keeps 320.
    assert_eq!(
        sidebar_width(900., 1000., Some(240.), CENTRE_MIN_WIDTH),
        440.
    );
    // Too small a window for both: the minimum still holds.
    assert_eq!(
        sidebar_width(900., 600., Some(240.), CENTRE_MIN_WIDTH),
        Sidebar::MIN_WIDTH
    );
}

#[gpui::test]
async fn a_broken_config_is_reported_and_never_overwritten(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    fs::write(&config_path, "{ not json").unwrap();
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    assert!(workspace.read_with(&cx, |w, _| w.notice.as_ref().is_some_and(|n| n.is_error)));

    let (_repo_dir, root) = repo();
    workspace.update(&mut cx, |w, cx| w.insert_project(root, cx));
    assert_eq!(fs::read_to_string(&config_path).unwrap(), "{ not json");
}

/// Renders the real UI offscreen with GPUI's Metal renderer and saves PNGs,
/// for checking how it looks. Run with:
/// `cargo test screenshots -- --ignored`, output in `target/screenshots`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};
    use std::sync::Arc;

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();

    let (dir, root) = repo();
    let demo = dir.path().join("demo-app");
    fs::rename(&root, &demo).unwrap();
    let root = demo.canonicalize().unwrap();
    fs::write(root.join(".env"), "PORT=3000\n").unwrap();
    fs::write(
        root.join("CLAUDE.md"),
        "# Demo app\n\nRun **every** test with `npm test`, and read the *sync* notes.\n\n## Links\n\n- [Design](docs/design.md)\n- <https://example.com>\n\n```ts\nconst port = 3000;\n```\n\n![logo](logo.png)\n",
    )
    .unwrap();
    fs::copy("assets/logo/heatblast-icon.png", root.join("logo.png")).unwrap();
    fs::write(
        root.join("seed.py"),
        "import os\n\n\nclass Seeder:\n    \"\"\"Fills the database.\"\"\"\n\n    def run(self, count: int = 10) -> None:\n        port = os.environ.get(\"PORT\", \"3000\")\n        for i in range(count):\n            print(f\"row {i} on {port}\\n\")  # escaped\n",
    )
    .unwrap();
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(
        root.join("src/sync.ts"),
        "export function sync(a: number) {\n  return a;\n}\n",
    )
    .unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-qm", "sync"]);

    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(1280.), px(800.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    // In front, as a person's window would be, so focus shows.
    cx.update_window(window.into(), |_, window, _| window.activate_window())
        .unwrap();

    let wait = |cx: &mut HeadlessAppContext, ms: u64| {
        let until = Instant::now() + Duration::from_millis(ms);
        while Instant::now() < until {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
        };
    let mouse_to = |cx: &mut HeadlessAppContext, x: f32, y: f32| {
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                    position: gpui::point(px(x), px(y)),
                    pressed_button: None,
                    modifiers: gpui::Modifiers::none(),
                }),
                cx,
            );
        })
        .unwrap();
    };
    let click = |cx: &mut HeadlessAppContext, x: f32, y: f32, button: gpui::MouseButton| {
        let position = gpui::point(px(x), px(y));
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button,
                    position,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 1,
                    first_mouse: false,
                }),
                cx,
            );
            window.dispatch_event(
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button,
                    position,
                    modifiers: gpui::Modifiers::none(),
                    click_count: 1,
                }),
                cx,
            );
        })
        .unwrap();
    };
    let shoot = |cx: &mut HeadlessAppContext, name: &str| {
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        let image = cx.capture_screenshot(window.into()).unwrap();
        image.save(out.join(format!("{name}.png"))).unwrap();
    };

    update(&mut cx, &mut |w, _, cx| {
        w.insert_project(root.clone(), cx);
        w.config
            .project_mut(&root)
            .unwrap()
            .shared_files
            .push(SharedFile {
                path: ".env".into(),
                ..SharedFile::default()
            });
    });
    wait(&mut cx, 300);
    let mut paths = Vec::new();
    // One name long enough to be cut off at the narrowest sidebar.
    for branch in ["feat/editor-sync", "feat/agent-tool-calls", "fix/auth"] {
        let path = git::tests::worktree_path(&root, branch);
        git::add_worktree(&root, &path, branch, Some("main")).unwrap();
        paths.push(git::listed_path(&root, &path));
    }
    fs::write(paths[0].join("src/sync.ts"), "export function sync(a: number, b: number) {\n  // Merge both sides.\n  return a + b;\n}\n").unwrap();
    fs::write(
        paths[0].join("src/merge.ts"),
        "export const merge = () => {};\n",
    )
    .unwrap();
    // A name long enough to need truncating in the changes list.
    fs::create_dir_all(paths[0].join("src/components/notifications")).unwrap();
    fs::write(
        paths[0].join("src/components/notifications/NotificationPreferencesPanel.test.tsx"),
        "it('saves', () => {});\n",
    )
    .unwrap();
    fs::write(paths[2].join("auth.ts"), "x\n").unwrap();
    update(&mut cx, &mut |w, _, cx| w.refresh_all(cx));
    wait(&mut cx, 600);

    let editor_sync = paths[0].clone();
    update(&mut cx, &mut |w, window, cx| {
        w.select(editor_sync.clone(), window, cx);
        w.open_terminal(&editor_sync, window, cx);
        w.open_terminal(&editor_sync, window, cx);
    });
    wait(&mut cx, 1500);
    let terminals: Vec<_> = cx.update(|app| {
        window.read(app).unwrap().sessions[&editor_sync]
            .terminals()
            .cloned()
            .collect()
    });
    let script = |text: &str| format!("clear; {text}\r");
    cx.update(|app| {
        terminals[0].read(app).type_text(&script(
            r"printf '\033[1;35m✻ Claude\033[0m  Implement editor sync\n\n  Reading source files…\n  Updating src/sync.ts\n  \033[32m✓ 2 files modified\033[0m\n\n\033[2m  Running tests…\033[0m\n'; ls -la --color=always src 2>/dev/null || ls -G src",
        ));
        terminals[1].read(app).type_text(&script(
            r"printf '\033[1;36m● Codex\033[0m  Review sync implementation\n\n  Inspecting changes…\n  Checking race conditions\n  \033[32m✓ Analysis complete\033[0m\n\n'; printf '\033[41m red \033[42m green \033[44m blue \033[0m 日本語 ╭─╮ ⏺ emoji: 🚀\n'",
        ));
    });
    wait(&mut cx, 1500);
    shoot(&mut cx, "1-terminals");
    // Find in the terminal shown, on a word it printed.
    update(&mut cx, &mut |_, window, cx| {
        terminals[1].update(cx, |t, cx| {
            t.open_find(window, cx);
            t.type_find("sync", cx);
        })
    });
    wait(&mut cx, 300);
    shoot(&mut cx, "1-terminal-find");
    update(&mut cx, &mut |_, window, cx| {
        terminals[1].update(cx, |t, cx| t.close_find(window, cx))
    });

    // An agent elsewhere that needs you: its flame.
    let fix_auth = paths[2].clone();
    update(&mut cx, &mut |w, window, cx| {
        w.open_terminal(&fix_auth, window, cx);
        w.select(editor_sync.clone(), window, cx);
    });
    wait(&mut cx, 2500);
    update(&mut cx, &mut |w, _, cx| {
        let terminal = w.sessions[&fix_auth].terminals().next().unwrap();
        terminal
            .read(cx)
            .type_text(&agent_reporting("state=blocked:app=claude-code"));
    });
    wait(&mut cx, 1000);

    // Hovering a project shows its settings button.
    mouse_to(&mut cx, 120., 68.);
    wait(&mut cx, 200);
    shoot(&mut cx, "1-project-hover");
    // A worktree's options: on hover, and its menu.
    mouse_to(&mut cx, 120., 132.);
    wait(&mut cx, 100);
    shoot(&mut cx, "1-worktree-hover");
    mouse_to(&mut cx, 243., 132.);
    wait(&mut cx, 100);
    click(&mut cx, 243., 132., gpui::MouseButton::Left);
    shoot(&mut cx, "1-worktree-menu");
    cx.advance_clock(Duration::from_millis(500));
    shoot(&mut cx, "1-worktree-menu");
    cx.update_window(window.into(), |_, window, cx| {
        window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
    })
    .unwrap();
    mouse_to(&mut cx, 700., 600.);

    // A worktree name that fits has no tooltip. At the narrowest sidebar
    // the long ones are cut off, and only those show their whole name.
    let cut = |cx: &mut HeadlessAppContext| {
        cx.update(|app| {
            let w = window.read(app).unwrap();
            let main = crate::paths::display(&w.projects[0].worktrees[0].entry.path);
            let cut: Vec<String> = w
                .cut_labels
                .borrow()
                .iter()
                .map(|k| k.to_string())
                .collect();
            (cut, main)
        })
    };
    assert!(
        cut(&mut cx).0.is_empty(),
        "every name fits: {:?}",
        cut(&mut cx).0
    );
    update(&mut cx, &mut |w, _, cx| {
        w.config.layout.left.width = crate::config::Sidebar::MIN_WIDTH;
        cx.notify();
    });
    wait(&mut cx, 200);
    let (names, main) = cut(&mut cx);
    assert!(!names.is_empty() && !names.contains(&main), "{names:?}");
    eprintln!("PROBE hover starts");
    // A tooltip waits half a second, then fades in, on the app's clock.
    mouse_to(&mut cx, 90., 125.);
    wait(&mut cx, 100);
    for _ in 0..4 {
        cx.advance_clock(Duration::from_millis(300));
        wait(&mut cx, 100);
    }
    shoot(&mut cx, "1-worktree-name-tooltip");
    eprintln!("PROBE hover shot taken");
    mouse_to(&mut cx, 90., 154.);
    wait(&mut cx, 100);
    for _ in 0..4 {
        cx.advance_clock(Duration::from_millis(300));
        wait(&mut cx, 100);
    }
    shoot(&mut cx, "1-worktree-name-fits");
    update(&mut cx, &mut |w, _, cx| {
        w.config.layout.left.width = crate::config::Layout::default().left.width;
        cx.notify();
    });
    mouse_to(&mut cx, 700., 600.);
    wait(&mut cx, 200);

    // The files panel, with `src` open, where an edit and a new file are.
    update(&mut cx, &mut |w, window, cx| {
        w.show_panel(Panel::Files, window, cx)
    });
    let sync = editor_sync.clone();
    update(&mut cx, &mut |w, _, cx| {
        if let Some((tree, _)) = &w.sessions[&sync].tree {
            tree.update(cx, |t, cx| t.toggle(Path::new("src"), cx));
        }
    });
    wait(&mut cx, 800);
    shoot(&mut cx, "1-files");

    // The history panel: the worktree's commits, newest first, with more
    // to load. Empty commits, so the diff stays as it is.
    for subject in [
        "Add the sync entry point",
        "Merge both sides in sync",
        "Handle a missing remote",
        "Retry once on a dropped connection",
        "Log each sync with its duration",
        "Keep local edits when the remote is older",
        "Test sync against an empty remote",
        "Name the sync function after what it does",
        "Explain the merge order in a comment",
        "Make the sync timeout configurable",
        "Sync the editor state on save",
    ] {
        run_git(
            &editor_sync,
            &["commit", "-q", "--allow-empty", "-m", subject],
        );
    }
    update(&mut cx, &mut |w, window, cx| {
        w.show_panel(Panel::History, window, cx)
    });
    wait(&mut cx, 1500);
    shoot(&mut cx, "1-history");

    // Go to File, with a few letters typed.
    update(&mut cx, &mut |w, window, cx| w.go_to_file(window, cx));
    wait(&mut cx, 500);
    update(&mut cx, &mut |w, _, cx| {
        if let Some(Modal::GoToFile { search, .. }) = &w.modal {
            search.update(cx, |s, cx| s.type_text("sync", cx));
        }
    });
    wait(&mut cx, 500);
    shoot(&mut cx, "1-go-to-file");
    // Find in Files, for a word in the worktree's files.
    update(&mut cx, &mut |w, window, cx| {
        w.close_modal(window, cx);
        w.find_in_files(window, cx);
        let panel = w
            .selected
            .as_ref()
            .and_then(|path| w.sessions.get(path))
            .and_then(|session| session.find.as_ref())
            .map(|(panel, _)| panel.clone());
        if let Some(panel) = panel {
            panel.update(cx, |p, cx| {
                p.type_text("sync", cx);
                p.set_files("src", "*.test.ts", cx);
            });
        }
    });
    wait(&mut cx, 1500);
    shoot(&mut cx, "1-search");
    update(&mut cx, &mut |w, window, cx| {
        w.close_modal(window, cx);
        w.show_panel(Panel::Files, window, cx);
    });
    wait(&mut cx, 300);

    // Right-clicking a file: its menu, to make, copy, rename and delete.
    mouse_to(&mut cx, 1040., 102.);
    click(&mut cx, 1040., 102., gpui::MouseButton::Right);
    wait(&mut cx, 300);
    shoot(&mut cx, "1-files-menu");
    cx.update_window(window.into(), |_, window, cx| {
        window.dispatch_keystroke(gpui::Keystroke::parse("escape").unwrap(), cx);
    })
    .unwrap();
    mouse_to(&mut cx, 700., 600.);
    wait(&mut cx, 200);

    // A click on the empty space below the rows selects nothing, so New
    // File goes at the top.
    click(&mut cx, 1040., 600., gpui::MouseButton::Left);
    wait(&mut cx, 100);
    let sync = editor_sync.clone();
    update(&mut cx, &mut |w, _, cx| {
        let tree = &w.sessions[&sync].tree.as_ref().unwrap().0;
        assert_eq!(tree.read(cx).selected(), None);
        assert_eq!(tree.read(cx).target_folder(), PathBuf::new());
    });

    // New File in `src`, typed in place; a taken name, said under it;
    // then Rename, the name picked.
    for (typed, shot) in [("retry.ts", "1-new-file"), ("sync.ts", "1-new-file-taken")] {
        let sync = editor_sync.clone();
        update(&mut cx, &mut |w, window, cx| {
            let tree = w.sessions[&sync].tree.as_ref().unwrap().0.clone();
            tree.update(cx, |t, cx| {
                t.select(Some("src"));
                t.start_new(NewEntry::File, window, cx);
                t.type_in_field(typed, cx);
            });
        });
        wait(&mut cx, 300);
        shoot(&mut cx, shot);
    }
    let sync = editor_sync.clone();
    update(&mut cx, &mut |w, window, cx| {
        let tree = w.sessions[&sync].tree.as_ref().unwrap().0.clone();
        tree.update(cx, |t, cx| {
            t.select(Some("src/sync.ts"));
            t.start_rename(window, cx);
        });
    });
    wait(&mut cx, 300);
    shoot(&mut cx, "1-rename");
    let sync = editor_sync.clone();
    update(&mut cx, &mut |w, _, cx| {
        let tree = w.sessions[&sync].tree.as_ref().unwrap().0.clone();
        tree.update(cx, |t, cx| t.cancel_field(cx));
    });
    wait(&mut cx, 200);

    update(&mut cx, &mut |w, window, cx| {
        w.toggle_sidebar(Edge::Left, window, cx);
        w.toggle_sidebar(Edge::Right, window, cx);
    });
    wait(&mut cx, 600);
    shoot(&mut cx, "1-sidebars-closed");
    update(&mut cx, &mut |w, window, cx| {
        w.toggle_sidebar(Edge::Left, window, cx);
        w.toggle_sidebar(Edge::Right, window, cx);
    });
    wait(&mut cx, 300);

    // A file open from the tree, with an edit not saved yet.
    update(&mut cx, &mut |w, window, cx| {
        w.open_file(&sync, Path::new("src/sync.ts"), window, cx)
    });
    wait(&mut cx, 600);
    update(&mut cx, &mut |w, window, cx| {
        if let Some(Item::Editor(editor)) = w.sessions[&sync].active_item()
            && let Some(state) = editor.read(cx).state()
        {
            state.update(cx, |state, cx| {
                use gpui::EntityInputHandler as _;
                state.set_selected_range(0..0, cx);
                state.replace_text_in_range(None, "// Called on every keystroke.\n", window, cx);
            });
        }
    });
    wait(&mut cx, 400);
    shoot(&mut cx, "2-editor");
    // Over the unsaved tab, its dot turns into ×.
    mouse_to(&mut cx, 570., 85.);
    wait(&mut cx, 200);
    shoot(&mut cx, "2-editor-unsaved-hover");
    mouse_to(&mut cx, 700., 600.);
    wait(&mut cx, 200);
    for (file, shot) in [
        ("seed.py", "2-editor-python"),
        ("CLAUDE.md", "2-editor-markdown"),
    ] {
        update(&mut cx, &mut |w, window, cx| {
            w.open_file(&sync, Path::new(file), window, cx)
        });
        wait(&mut cx, 600);
        shoot(&mut cx, shot);
    }
    // The Markdown file rendered, with the image it names beside it, then
    // its text again; and an image in the viewer.
    update(&mut cx, &mut |_, window, cx| {
        window.dispatch_action(Box::new(crate::editor::TogglePreview), cx)
    });
    wait(&mut cx, 1500);
    shoot(&mut cx, "2-editor-markdown-preview");
    update(&mut cx, &mut |_, window, cx| {
        window.dispatch_action(Box::new(crate::editor::TogglePreview), cx)
    });
    update(&mut cx, &mut |w, window, cx| {
        w.open_file(&sync, Path::new("logo.png"), window, cx)
    });
    wait(&mut cx, 600);
    shoot(&mut cx, "2-editor-image");
    // Small and tall, it's still in the middle.
    let mark = sync.join("mark.png");
    fs::copy("assets/logo/heatblast-mark.png", &mark).unwrap();
    update(&mut cx, &mut |w, window, cx| {
        w.open_file(&sync, Path::new("mark.png"), window, cx)
    });
    wait(&mut cx, 600);
    shoot(&mut cx, "2-editor-image-small");
    update(&mut cx, &mut |w, window, cx| w.close_active_tab(window, cx));
    fs::remove_file(mark).unwrap();

    // The editor's search bar draws gpui-component's own icons, which only
    // appear if Heatblast's asset source serves them.
    update(&mut cx, &mut |_, window, cx| {
        window.dispatch_action(Box::new(gpui_component::input::Search), cx)
    });
    wait(&mut cx, 300);
    shoot(&mut cx, "2-editor-search");

    update(&mut cx, &mut |w, window, cx| {
        w.show_panel(Panel::Changes, window, cx);
        w.open_changes(&sync, Some("src/sync.ts".into()), window, cx);
    });
    wait(&mut cx, 800);
    shoot(&mut cx, "2-changes");

    // Something staged, something not, and a new file: the Changes tab.
    fs::write(
        sync.join("src/queue.ts"),
        "export const queue: string[] = [];\n",
    )
    .unwrap();
    run_git(&sync, &["add", "src/queue.ts"]);
    fs::write(
        sync.join("notes.md"),
        "# Notes\n\nSync merges both sides.\n",
    )
    .unwrap();
    update(&mut cx, &mut |w, window, cx| {
        w.open_review(&sync, Review::Local, None, window, cx);
        w.load_diff(&sync, cx);
    });
    wait(&mut cx, 800);
    shoot(&mut cx, "2-changes-local");
    // With an origin that has the main branch but not this one: the push
    // button counts the commits it would publish.
    let remote = dir.path().join("remote.git");
    run_git(
        dir.path(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    run_git(
        &root,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    run_git(&root, &["push", "-q", "origin", "HEAD"]);
    update(&mut cx, &mut |w, _, cx| w.load_diff(&sync, cx));
    wait(&mut cx, 800);
    shoot(&mut cx, "2-changes-push-count");
    // Over a row of the panel: its buttons.
    mouse_to(&mut cx, 1100., 150.);
    wait(&mut cx, 200);
    shoot(&mut cx, "2-changes-panel-hover");
    // Two lines of sync.ts picked, to take on their own.
    update(&mut cx, &mut |w, _, cx| {
        let local = &w.sessions[&sync].local;
        let Some(f) = local
            .files
            .iter()
            .position(|f| f.path == Path::new("src/sync.ts"))
        else {
            return;
        };
        let changed: Vec<usize> = local.files[f].hunks[0]
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| matches!(l.kind, LineKind::Added | LineKind::Removed))
            .map(|(ix, _)| ix)
            .collect();
        let Some(hunk) = scm_panel::HunkId::at(local, f, 0) else {
            return;
        };
        for &l in changed.iter().take(1).chain(changed.iter().skip(2).take(1)) {
            w.pick_line(&sync, &hunk, l, false, cx);
        }
    });
    wait(&mut cx, 200);
    shoot(&mut cx, "2-changes-picked");
    mouse_to(&mut cx, 700., 600.);
    wait(&mut cx, 100);

    update(&mut cx, &mut |w, window, cx| {
        w.open_settings(root.clone(), window, cx);
    });
    wait(&mut cx, 200);
    shoot(&mut cx, "3-settings");

    let linked = paths.clone();
    update(&mut cx, &mut |w, _, cx| {
        if let Some(Modal::Settings { unlink, .. }) = &mut w.modal {
            *unlink = Some((".env".into(), linked.clone()));
        }
        cx.notify();
    });
    wait(&mut cx, 100);
    shoot(&mut cx, "3-settings-unlink");

    update(&mut cx, &mut |w, window, cx| {
        w.close_modal(window, cx);
        w.open_new_worktree(root.clone(), window, cx);
        if let Some(Modal::NewWorktree { input, .. }) = &w.modal {
            input.update(cx, |input, cx| input.set_text("feat/review-ui", cx));
        }
    });
    wait(&mut cx, 200);
    shoot(&mut cx, "4-new-worktree");
    // The start branch's dropdown, open.
    mouse_to(&mut cx, 636., 467.);
    wait(&mut cx, 100);
    click(&mut cx, 636., 467., gpui::MouseButton::Left);
    // Popups fade in on the app's clock, which here moves only when told.
    shoot(&mut cx, "4-new-worktree-branches");
    cx.advance_clock(Duration::from_millis(500));
    shoot(&mut cx, "4-new-worktree-branches");

    update(&mut cx, &mut |w, window, cx| {
        w.close_modal(window, cx);
        w.selected = None;
        cx.notify();
    });
    wait(&mut cx, 200);
    shoot(&mut cx, "5-nothing-selected");
}

/// Times reading the CHANGES panel on a big repository: the old review
/// alone against the panel's one read (status, staged, unstaged and the
/// review, on one index copy). Point `HEATBLAST_BENCH_REPO` at one; it's
/// only read.
#[test]
#[ignore = "measures; needs HEATBLAST_BENCH_REPO"]
fn bench_changes_panel() {
    let Some(repo) = std::env::var_os("HEATBLAST_BENCH_REPO").map(PathBuf::from) else {
        return;
    };
    let median = |mut times: Vec<Duration>| {
        times.sort();
        times[times.len() / 2].as_secs_f64() * 1000.
    };
    let base = git::detect_base(&repo);
    let none = HashSet::new();
    let (mut review, mut panel) = (vec![], vec![]);
    let mut counts = (0, 0, 0);
    for _ in 0..7 {
        let started = Instant::now();
        diff::collect(&repo, base.as_deref(), &none, diff::Limits::DEFAULT).unwrap();
        review.push(started.elapsed());
        let started = Instant::now();
        let read =
            crate::scm::read(&repo, base.as_deref(), &none, &none, diff::Limits::DEFAULT).unwrap();
        panel.push(started.elapsed());
        counts = (
            read.local.staged,
            read.local.files.len() - read.local.staged,
            read.since.unwrap().files.len(),
        );
    }
    println!(
        "{}: review alone {:.1} ms, whole panel {:.1} ms ({} staged, {} unstaged, {} since {:?})",
        crate::paths::display(&repo),
        median(review),
        median(panel),
        counts.0,
        counts.1,
        counts.2,
        base
    );
}

/// Times refreshing a big project: the list of worktrees, then each
/// worktree's changes, one after another and through the app's queue's
/// parallelism. Point `HEATBLAST_BENCH_REPO` at one.
#[test]
#[ignore = "measures; needs HEATBLAST_BENCH_REPO"]
fn bench_refresh() {
    let Some(repo) = std::env::var_os("HEATBLAST_BENCH_REPO").map(PathBuf::from) else {
        return;
    };
    let median = |mut times: Vec<Duration>| {
        times.sort();
        times[times.len() / 2].as_secs_f64() * 1000.
    };
    let state = load_project(&repo, None, Origin::default(), &mut git::Reflogs::default()).unwrap();
    let paths: Vec<PathBuf> = state.worktrees.iter().map(|w| w.path.clone()).collect();
    let (mut list, mut one, mut serial, mut parallel, mut ignored) =
        (vec![], vec![], vec![], vec![], vec![]);
    for _ in 0..5 {
        let started = Instant::now();
        load_project(&repo, None, Origin::default(), &mut git::Reflogs::default()).unwrap();
        list.push(started.elapsed());

        let started = Instant::now();
        load_worktree(&paths[1], state.base.clone(), None, false);
        one.push(started.elapsed());

        let started = Instant::now();
        for path in &paths {
            load_worktree(path, state.base.clone(), None, false);
        }
        serial.push(started.elapsed());

        let started = Instant::now();
        let limit = crate::refresh::default_limit();
        std::thread::scope(|scope| {
            for chunk in paths.chunks(paths.len().div_ceil(limit)) {
                let base = state.base.clone();
                scope.spawn(move || {
                    for path in chunk {
                        load_worktree(path, base.clone(), None, false);
                    }
                });
            }
        });
        parallel.push(started.elapsed());

        // A build writing into an ignored folder.
        let started = Instant::now();
        let changed = (0..200)
            .map(|i| PathBuf::from(format!("node_modules/dep{i}/lib/x1.js")))
            .collect();
        let result = load_worktree(&paths[1], state.base.clone(), Some(changed), false);
        assert!(result.files.is_none());
        ignored.push(started.elapsed());
    }
    println!(
        "{} worktrees: list {:.0} ms; one worktree {:.0} ms; all, one at a time {:.0} ms; \
         all, {} at a time {:.0} ms; 200 ignored paths {:.0} ms",
        paths.len(),
        median(list),
        median(one),
        median(serial),
        crate::refresh::default_limit(),
        median(parallel),
        median(ignored),
    );
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "measures heap usage; run alone"]
fn bench_worktree_memory() {
    use crate::heap_mib;
    let (_dir, root) = repo();
    for n in 0..100 {
        let source = format!("pub fn example_{n}() -> usize {{ {n} }}\n").repeat(300);
        fs::write(root.join(format!("example_{n}.rs")), source).unwrap();
    }
    let mut session = Session::new();
    let before = heap_mib();
    let report = |stage: &str| println!("{stage}: {:.2} MiB", heap_mib() - before);
    let paths = (0..100_000)
        .map(|i| PathBuf::from(format!("src/modules/component_{i}/main.rs")))
        .collect();
    session.search_files = Some(Arc::new(FileList::new(paths)));
    report("100,000 paths");
    let files = diff::collect(&root, None, &Default::default(), diff::Limits::DEFAULT)
        .unwrap()
        .files;
    let rows = build_rows(&files, None);
    let colors = diff::syntax_colors(&root, &files, &session.diff.color_cache);
    let lines: usize = colors.iter().flatten().flatten().map(Vec::len).sum();
    assert_eq!(lines, 30_000);
    take_files(&mut session.diff, files, 0, rows, Some(colors));
    session.rebuild_panel();
    report("with 30,000 highlighted lines");
    session.unload();
    report("after switching worktrees");
    drop(session);
    report("after closing");
}

/// Times the Changes view on a worktree with a huge diff: reading it, laying
/// it out, and drawing frames while scrolling. Point `HEATBLAST_BENCH_DIFF`
/// at a worktree with many changes.
// Draws offscreen with the Mac's text system, like `screenshots`.
#[cfg(target_os = "macos")]
#[test]
#[ignore = "measures; needs HEATBLAST_BENCH_DIFF"]
fn bench_huge_diff() {
    use gpui::{AppContext as _, HeadlessAppContext, size};
    use std::sync::Arc;

    let Some(repo) = std::env::var_os("HEATBLAST_BENCH_DIFF").map(PathBuf::from) else {
        return;
    };
    let rss = || {
        let out = std::process::Command::new("ps")
            .args(["-o", "rss=", "-p", &std::process::id().to_string()])
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout)
            .trim()
            .parse::<u64>()
            .unwrap_or(0)
            / 1024
    };
    let ms = |d: Duration| d.as_secs_f64() * 1000.;
    let before = rss();
    let started = Instant::now();
    let files = diff::collect(&repo, None, &Default::default(), diff::Limits::DEFAULT)
        .unwrap()
        .files;
    let collect = started.elapsed();
    let lines: usize = files
        .iter()
        .flat_map(|f| &f.hunks)
        .map(|h| h.lines.len())
        .sum();
    println!(
        "collect: {:.0} ms, {} files, {} lines kept, {} MB more memory",
        ms(collect),
        files.len(),
        lines,
        rss().saturating_sub(before)
    );
    drop(files);

    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let window = cx
        .open_window(size(px(1600.), px(1000.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    // In front, as a person's window would be, so focus shows.
    cx.update_window(window.into(), |_, window, _| window.activate_window())
        .unwrap();
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
        };
    let draw = |cx: &mut HeadlessAppContext| {
        let started = Instant::now();
        cx.update_window(window.into(), |_, window, cx| {
            window.refresh();
            window.draw(cx).clear(cx);
        })
        .unwrap();
        started.elapsed()
    };
    let root = repo.clone();
    update(&mut cx, &mut |w, _, cx| w.insert_project(root.clone(), cx));
    let until_loaded = Instant::now();
    loop {
        cx.run_until_parked();
        if cx.update(|app| window.read(app).unwrap().projects[0].loaded) {
            break;
        }
        assert!(until_loaded.elapsed() < Duration::from_secs(60));
        std::thread::sleep(Duration::from_millis(10));
    }
    let worktree = cx.update(|app| {
        window.read(app).unwrap().projects[0].worktrees[0]
            .entry
            .path
            .clone()
    });
    let before = rss();
    let started = Instant::now();
    update(&mut cx, &mut |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.open_changes(&worktree, None, window, cx);
    });
    // The longest frame while the diff loads, which is how long the app
    // would freeze.
    let mut longest = Duration::ZERO;
    loop {
        cx.run_until_parked();
        longest = longest.max(draw(&mut cx));
        let loaded = cx.update(|app| {
            window
                .read(app)
                .unwrap()
                .sessions
                .get(&worktree)
                .is_some_and(|s| s.diff.load != Load::Never)
        });
        if loaded {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::sleep(Duration::from_millis(5));
    }
    let shown = started.elapsed();
    let rows = cx.update(|app| {
        window.read(app).unwrap().sessions[&worktree]
            .diff
            .rows
            .len()
    });
    println!(
        "shown in {:.0} ms, longest frame {:.0} ms, {} rows, {} MB more memory",
        ms(shown),
        ms(longest),
        rows,
        rss().saturating_sub(before)
    );

    // Syntax colours follow in the background.
    let started = Instant::now();
    loop {
        cx.run_until_parked();
        let coloured = cx.update(|app| {
            let diff = &window.read(app).unwrap().sessions[&worktree].diff;
            diff.files.is_empty() || !diff.colors.is_empty()
        });
        if coloured {
            break;
        }
        assert!(started.elapsed() < Duration::from_secs(120));
        std::thread::sleep(Duration::from_millis(5));
    }
    let files = cx.update(|app| {
        window.read(app).unwrap().sessions[&worktree]
            .diff
            .files
            .clone()
    });
    let cache = Default::default();
    let cold = Instant::now();
    let colors = diff::syntax_colors(&worktree, &files, &cache);
    let cold = cold.elapsed();
    let warm = Instant::now();
    diff::syntax_colors(&worktree, &files, &cache);
    println!(
        "colours: on screen {:.0} ms after the diff; {} files coloured in {:.0} ms, {:.0} ms from the cache",
        ms(started.elapsed()),
        colors.iter().filter(|c| c.is_some()).count(),
        ms(cold),
        ms(warm.elapsed())
    );

    let mut frames = Vec::new();
    for i in 0..200 {
        let row = rows * i / 200;
        update(&mut cx, &mut |w, _, _| {
            w.sessions[&worktree]
                .diff
                .scroll
                .scroll_to(gpui::ListOffset {
                    item_ix: row,
                    offset_in_item: px(0.),
                })
        });
        frames.push(draw(&mut cx));
    }
    // The file list scrolls too.
    let files = cx.update(|app| {
        window.read(app).unwrap().sessions[&worktree]
            .diff
            .files
            .len()
    });
    for i in 0..100 {
        update(&mut cx, &mut |w, _, _| {
            w.sessions[&worktree]
                .scm
                .scroll
                .scroll_to_item_strict(files * i / 100, ScrollStrategy::Top)
        });
        frames.push(draw(&mut cx));
    }
    frames.sort();
    println!(
        "scrolling: frame median {:.2} ms, p99 {:.2} ms, worst {:.2} ms",
        ms(frames[frames.len() / 2]),
        ms(frames[frames.len() * 99 / 100]),
        ms(frames[frames.len() - 1])
    );
}

/// The New Worktree dialog at the smallest window, with the longest error
/// it shows, to check the error and the buttons both stay in view. Run with
/// `cargo test new_worktree_dialog_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn new_worktree_dialog_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};
    use std::sync::Arc;

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, root) = repo();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    for (name, width, height) in [("short", 720., 420.), ("tall", 1280., 800.)] {
        let config_path = dir.path().join(format!("config-{name}.json"));
        let window = cx
            .open_window(size(px(width), px(height)), move |window, cx| {
                cx.new(|cx| Workspace::new(config_path, window, cx))
            })
            .unwrap();
        // In front, as a person's window would be, so focus shows.
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        let wait = |cx: &mut HeadlessAppContext| {
            let until = Instant::now() + Duration::from_millis(400);
            while Instant::now() < until {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };
        let root = root.clone();
        cx.update(|app| {
            window
                .update(app, |w, window, cx| {
                    w.insert_project(root.clone(), cx);
                    w.open_new_worktree(root.clone(), window, cx);
                })
                .unwrap()
        });
        wait(&mut cx);
        cx.update(|app| {
            window
                .update(app, |w, _, cx| {
                    if let Some(Modal::NewWorktree { input, .. }) = &w.modal {
                        input.update(cx, |input, cx| input.set_text("feat/review-ui", cx));
                    }
                    // Shows the folder line, as typing does.
                    w.new_worktree_changed(cx);
                    if let Some(Modal::NewWorktree { error, .. }) = &mut w.modal {
                        *error = Some(
                            "main and upstream/main have both moved: main has 1 commit that \
                             upstream/main doesn't, and upstream/main has 1 commit that main \
                             doesn't. Pull main to combine them, or pick upstream/main to start \
                             from upstream's. Or uncheck \"Fetch first\" to use what's already \
                             on this Mac."
                                .into(),
                        );
                    }
                    cx.notify();
                })
                .unwrap()
        });
        wait(&mut cx);
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        let image = cx.capture_screenshot(window.into()).unwrap();
        image
            .save(out.join(format!("new-worktree-{name}.png")))
            .unwrap();
    }
}

/// The diff's file headers, at the top and scrolled into a file, and the
/// Delete Worktree dialog with its box off and on, at the smallest window
/// and a usual one. Run with
/// `cargo test diff_header_and_delete_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn diff_header_and_delete_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};
    use std::sync::Arc;

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, root) = repo();
    let wt = dir.path().join("review-ui");
    run_git(
        &root,
        &[
            "worktree",
            "add",
            "-qb",
            "feat/review-ui",
            wt.to_str().unwrap(),
        ],
    );
    let wt = git::listed_path(&root, &wt);
    fs::create_dir_all(wt.join("src/components")).unwrap();
    let long: String = (0..40)
        .map(|i| format!("export const value{i} = {i};\n"))
        .collect();
    fs::write(wt.join("src/components/sidebar.ts"), &long).unwrap();
    fs::write(wt.join("src/sync.ts"), "export const port = 3000;\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-qm", "sidebar"]);
    fs::write(
        wt.join("src/components/sidebar.ts"),
        long.replace("value", "item"),
    )
    .unwrap();
    fs::write(wt.join("src/sync.ts"), "export const port = 4000;\n").unwrap();
    fs::write(wt.join("src/util.ts"), "export {};\n").unwrap();
    fs::remove_file(wt.join("README.md")).unwrap();
    run_git(&wt, &["add", "src/util.ts"]);
    // To clean up: finished work, some with its worktree, and some not
    // finished, or with something to keep.
    for name in ["feat/login", "fix/typo-in-readme", "agent/one", "agent/two"] {
        let file = name.replace('/', "-");
        run_git(&root, &["switch", "-qc", name, "main"]);
        fs::write(root.join(&file), "done\n").unwrap();
        run_git(&root, &["add", &file]);
        run_git(&root, &["commit", "-qm", name]);
        run_git(&root, &["switch", "-q", "main"]);
        run_git(&root, &["merge", "-q", "--squash", name]);
        run_git(&root, &["commit", "-qm", "squashed"]);
    }
    for name in ["codex/try-a-faster-parser", "claude/dark-mode"] {
        run_git(&root, &["switch", "-qc", name]);
        run_git(&root, &["commit", "-q", "--allow-empty", "-m", "wip"]);
        run_git(&root, &["switch", "-q", "main"]);
    }
    for (name, new) in [
        ("feat/login", false),
        ("fix/typo-in-readme", false),
        ("idea", true),
    ] {
        let path = dir.path().join(name.replace('/', "-"));
        let path = path.to_str().unwrap();
        let args = if new {
            ["worktree", "add", "-qb", name, path]
        } else {
            ["worktree", "add", "-q", path, name]
        };
        run_git(&root, &args);
    }
    let build = dir.path().join("feat-login/target");
    fs::create_dir(&build).unwrap();
    fs::write(dir.path().join("feat-login/.gitignore"), "target\n").unwrap();
    fs::write(build.join("app"), vec![1; 2_500_000]).unwrap();
    run_git(&dir.path().join("feat-login"), &["add", ".gitignore"]);
    run_git(&dir.path().join("feat-login"), &["commit", "-qm", "ignore"]);
    run_git(&root, &["merge", "-q", "--squash", "feat/login"]);
    run_git(&root, &["commit", "-qm", "squashed"]);

    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    for (size_name, width, height) in [("short", 720., 420.), ("tall", 1280., 800.)] {
        let config_path = dir.path().join(format!("config-{size_name}.json"));
        let window = cx
            .open_window(size(px(width), px(height)), move |window, cx| {
                cx.new(|cx| Workspace::new(config_path, window, cx))
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        let update =
            |cx: &mut HeadlessAppContext,
             f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
                cx.update(|app| {
                    window
                        .update(app, |w, window, cx| f(w, window, cx))
                        .unwrap()
                });
                let until = Instant::now() + Duration::from_millis(600);
                while Instant::now() < until {
                    cx.run_until_parked();
                    std::thread::sleep(Duration::from_millis(20));
                }
            };
        let shoot = |cx: &mut HeadlessAppContext, name: &str| {
            cx.update_window(window.into(), |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
            let image = cx.capture_screenshot(window.into()).unwrap();
            image
                .save(out.join(format!("{name}-{size_name}.png")))
                .unwrap();
        };
        update(&mut cx, &mut |w, _, cx| w.insert_project(root.clone(), cx));
        update(&mut cx, &mut |w, window, cx| {
            w.select(wt.clone(), window, cx);
            w.show_panel(Panel::Changes, window, cx);
            let file = Some(("src/sync.ts".into(), false));
            w.open_review(&wt, Review::Local, file, window, cx);
        });
        shoot(&mut cx, "diff-header-picked");
        update(&mut cx, &mut |w, _, cx| {
            let local = &w.sessions[&wt].local;
            let row = local.file_rows[local.staged + 1];
            local.scroll.scroll_to(gpui::ListOffset {
                item_ix: row + 8,
                offset_in_item: px(10.),
            });
            cx.notify();
        });
        shoot(&mut cx, "diff-header-scrolled");
        update(&mut cx, &mut |w, window, cx| {
            w.remove_worktree(wt.clone(), window, cx)
        });
        shoot(&mut cx, "delete-worktree");
        update(&mut cx, &mut |w, _, cx| {
            if let Some(Modal::DeleteWorktree {
                folder,
                ignored,
                stops,
                ..
            }) = &mut w.modal
            {
                *folder = "~/heatblast/workspaces/app/feat/review-ui".into();
                *ignored = [".env.local", "data/dev.sqlite", "notes.txt", "a", "b"]
                    .map(String::from)
                    .to_vec();
                *stops = vec!["2 terminals running a program will be stopped.".into()];
            }
            cx.notify();
        });
        shoot(&mut cx, "delete-worktree-losses");
        update(&mut cx, &mut |w, _, cx| w.set_delete_branch(true, cx));
        shoot(&mut cx, "delete-worktree-branch");
        update(&mut cx, &mut |w, _, cx| {
            if let Some(Modal::DeleteWorktree {
                branch: Some(branch),
                ..
            }) = &mut w.modal
            {
                branch.in_base = Some("origin/main".into());
            }
            w.set_delete_branch(false, cx);
        });
        shoot(&mut cx, "delete-worktree-squashed");
        update(&mut cx, &mut |w, window, cx| w.close_modal(window, cx));
        update(&mut cx, &mut |w, window, cx| {
            w.open_clean_up(root.clone(), window, cx)
        });
        shoot(&mut cx, "clean-up");
        update(&mut cx, &mut |w, _, cx| {
            w.pick_safe(cx);
            if let Some(Modal::CleanUp(c)) = &mut w.modal {
                let name = "codex/try-a-faster-parser";
                let key = c
                    .items()
                    .iter()
                    .find(|item| item.name == name)
                    .map(|i| i.key());
                c.picked.extend(key);
            }
        });
        shoot(&mut cx, "clean-up-picked");
        update(&mut cx, &mut |w, _, cx| {
            if let Some(Modal::CleanUp(c)) = &mut w.modal {
                c.with_branches = true;
                c.note = Some((
                    "Deleted 3 worktrees and 5 branches, freeing 4.2 GB.".into(),
                    false,
                ));
                c.scroll.scroll_to_bottom();
            }
            cx.notify();
        });
        shoot(&mut cx, "clean-up-end");
        update(&mut cx, &mut |w, window, cx| w.close_modal(window, cx));
        fs::write(root.join(".worktreeinclude"), ".env\n.env.local\n").unwrap();
        update(&mut cx, &mut |w, window, cx| {
            w.config.project_mut(&root).unwrap().shared_files = vec![SharedFile {
                path: "node_modules/.cache".into(),
                ..SharedFile::default()
            }];
            w.open_settings(root.clone(), window, cx)
        });
        shoot(&mut cx, "settings");
        // The base branch's dropdown, open: not cut off in a short window.
        let at = gpui::point(px(width / 2.), px(if height < 500. { 172. } else { 210. }));
        for down in [true, false] {
            let (button, modifiers) = (gpui::MouseButton::Left, gpui::Modifiers::none());
            let event = if down {
                gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                    button,
                    position: at,
                    modifiers,
                    click_count: 1,
                    first_mouse: false,
                })
            } else {
                gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                    button,
                    position: at,
                    modifiers,
                    click_count: 1,
                })
            };
            cx.update_window(window.into(), |_, window, cx| {
                window.dispatch_event(event, cx);
            })
            .unwrap();
        }
        shoot(&mut cx, "settings-branches");
        cx.advance_clock(Duration::from_millis(500));
        shoot(&mut cx, "settings-branches");
        update(&mut cx, &mut |w, _, cx| {
            if let Some(Modal::Settings {
                scroll,
                note,
                unlink,
                ..
            }) = &mut w.modal
            {
                *note = Some("Updated 3 worktrees.".into());
                *unlink = Some((".env".into(), vec![wt.clone()]));
                scroll.scroll_to_bottom();
            }
            cx.notify();
        });
        shoot(&mut cx, "settings-end");
        fs::remove_file(root.join(".worktreeinclude")).unwrap();
        update(&mut cx, &mut |w, window, cx| w.close_modal(window, cx));
    }
}

/// What's shown with no worktree selected, in a usual and a small window.
/// `cargo test welcome_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn welcome_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, one) = repo();
    let (_other, two) = repo();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    for (name, width, height) in [("usual", 1280., 800.), ("small", 720., 420.)] {
        let config_path = dir.path().join(format!("config-{name}.json"));
        let window = cx
            .open_window(size(px(width), px(height)), move |window, cx| {
                cx.new(|cx| Workspace::new(config_path, window, cx))
            })
            .unwrap();
        for (step, add) in [("empty", None), ("one", Some(&one)), ("two", Some(&two))] {
            cx.update(|app| {
                window
                    .update(app, |w, _, cx| {
                        if let Some(root) = add {
                            w.insert_project(root.clone(), cx);
                        }
                    })
                    .unwrap()
            });
            let until = Instant::now() + Duration::from_millis(600);
            while Instant::now() < until {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
            cx.update_window(window.into(), |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(out.join(format!("welcome-{step}-{name}.png")))
                .unwrap();
        }
    }
}

/// The History panel's line between a branch's commits and its base's, with
/// messages long enough to reach under the base's name, in each theme.
/// `cargo test history_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn history_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, root) = repo();
    let commit = |subject: &str| {
        run_git(&root, &["commit", "-q", "--allow-empty", "-m", subject]);
    };
    for n in 1..=11 {
        commit(&format!(
            "Keep typing gg in step {n} of the sync when the remote is older"
        ));
    }
    run_git(&root, &["switch", "-qc", "feat"]);
    commit("Retry a sync once when the connection drops halfway through");
    commit("Log each sync");
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(1000.), px(560.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
            let until = Instant::now() + Duration::from_millis(1500);
            while Instant::now() < until {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
            }
        };
    update(&mut cx, &mut |w, _, cx| w.insert_project(root.clone(), cx));
    update(&mut cx, &mut |w, window, cx| {
        let path = w.projects[0].worktrees[0].entry.path.clone();
        w.select(path, window, cx);
        w.show_panel(Panel::History, window, cx);
    });
    for theme in theme::Theme::ALL {
        update(&mut cx, &mut |w, _, cx| w.pick_theme(theme, cx));
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("history-{}.png", theme.name())))
            .unwrap();
    }
}

/// The sidebar grouped by owner, with a picture and with initials.
/// `cargo test sidebar_avatar_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn sidebar_avatar_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut kept = Vec::new();
    let mut roots = Vec::new();
    for (name, origin) in [
        ("heatblast", Some("git@github.com:acme/heatblast.git")),
        ("billing-service", None),
        ("web", Some("https://github.com/acme/web")),
        ("site", Some("https://github.com/some-one/site")),
        ("dotfiles", None),
        ("myNotes", None),
        ("a-project-with-quite-a-long-name-to-cut-off", None),
    ] {
        let (made, root) = repo();
        let named = dir.path().canonicalize().unwrap().join(name);
        fs::rename(&root, &named).unwrap();
        if let Some(origin) = origin {
            run_git(&named, &["remote", "add", "origin", origin]);
        }
        if name == "heatblast" {
            for n in 1..=10 {
                add_worktree(&named, &format!("feature-{n}"));
            }
        }
        kept.push(made);
        roots.push(named);
    }
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(900.), px(480.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    cx.update(|app| {
        window
            .update(app, |w, _, cx| {
                w.avatars.folder = Some(dir.path().join("avatars"));
                w.avatars.download = Arc::new(|owner| {
                    anyhow::ensure!(owner == "acme", "no picture");
                    Ok(include_bytes!("../assets/logo/heatblast-icon.png").to_vec())
                });
                for root in &roots {
                    w.insert_project(root.clone(), cx);
                }
            })
            .unwrap()
    });
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    cx.update_window(window.into(), |_, window, _| window.refresh())
        .unwrap();
    cx.run_until_parked();
    cx.capture_screenshot(window.into())
        .unwrap()
        .save(out.join("sidebar-avatars.png"))
        .unwrap();
    // Among the first project's worktrees, its name and owner stay on top,
    // until the next owner, after both of the first one's projects, has
    // pushed that about halfway out.
    let next_owner = cx.update(|app| {
        window
            .update(app, |w, _, _| {
                let list = w.sidebar_scroll.bounds();
                w.sidebar_scroll.bounds_for_item(3).unwrap().top() - list.top()
            })
            .unwrap()
    });
    for (name, y) in [
        ("sidebar-stuck", px(-180.)),
        ("sidebar-pushed-out", -(next_owner + px(2.))),
    ] {
        cx.update(|app| {
            window
                .update(app, |w, _, cx| {
                    w.sidebar_scroll.set_offset(gpui::point(px(0.), y));
                    cx.notify();
                })
                .unwrap()
        });
        cx.run_until_parked();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("{name}.png")))
            .unwrap();
    }
    // Two of its worktrees and another project's starred: in the full list,
    // with the pointer on one, then with the rest hidden and its menu open.
    let position = gpui::point(px(244.), px(172.));
    let button = MouseButton::Left;
    let hover = gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
        position,
        ..Default::default()
    });
    let press = gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
        position,
        button,
        click_count: 1,
        ..Default::default()
    });
    let release = gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
        position,
        button,
        click_count: 1,
        ..Default::default()
    });
    cx.update(|app| {
        window
            .update(app, |w, _, cx| {
                w.sidebar_scroll.set_offset(gpui::point(px(0.), px(0.)));
                for (project, worktree) in [(0, 0), (0, 1), (2, 0)] {
                    let entry = &w.projects[project].worktrees[worktree].entry;
                    w.toggle_star(&entry.path.clone(), cx);
                }
            })
            .unwrap()
    });
    for (name, events) in [
        ("sidebar-starred-hover", vec![hover]),
        ("sidebar-starred-only", vec![]),
        ("sidebar-starred-menu", vec![press, release]),
    ] {
        if name == "sidebar-starred-only" {
            cx.update(|app| {
                window
                    .update(app, |w, _, cx| w.show_starred(true, cx))
                    .unwrap()
            });
        }
        cx.run_until_parked();
        for event in events {
            cx.update_window(window.into(), |_, window, cx| {
                window.dispatch_event(event, cx);
                window.refresh();
            })
            .unwrap();
            cx.run_until_parked();
        }
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("{name}.png")))
            .unwrap();
    }
}

/// What to type for a stand-in for an agent, which reports `first`, then
/// each line typed to it.
fn agent_reporting(first: &str) -> String {
    let report = r#"printf "\033]7501;%s\007""#;
    format!(
        "clear; sh -c 'stty -echo; {report} {first}; while read -r l; do {report} \"$l\"; done'\r"
    )
}

/// Flames follow what agents report: in the list, on a folded project's
/// heading and on tabs. What's done goes quiet once it's been looked at.
#[gpui::test]
async fn flames_show_what_agents_are_doing(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    add_worktree(&root, "feat");
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    cx.update(|window, _| window.activate_window());
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "the worktrees", |cx| {
        cx.debug_bounds("worktree-feat").is_some()
    });
    let wt = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[1].entry.path.clone());
    let lit = |cx: &mut VisualTestContext, heat: Option<Heat>| {
        const FLAMES: [(Heat, &str); 5] = [
            (Heat::Quiet, "flame-Quiet"),
            (Heat::Working, "flame-Working"),
            (Heat::Done, "flame-Done"),
            (Heat::Failed, "flame-Failed"),
            (Heat::NeedsYou, "flame-NeedsYou"),
        ];
        FLAMES
            .iter()
            .all(|(is, name)| cx.debug_bounds(name).is_some() == (Some(*is) == heat))
    };
    let says = |cx: &mut VisualTestContext, path: &Path| {
        workspace.read_with(cx, |w, cx| w.flame_in(path, cx).map(|(_, doing)| doing))
    };
    workspace.update_in(&mut cx, |w, window, cx| w.open_terminal(&wt, window, cx));
    wait_for(&mut cx, "the terminal", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&wt].terminals().next().is_some())
    });
    let terminal = workspace.read_with(&cx, |w, _| {
        w.sessions[&wt].terminals().next().unwrap().clone()
    });
    let report = |cx: &mut VisualTestContext, state: &str| {
        let line = format!("state={state}:app=claude-code\r");
        terminal.read_with(cx, |t, _| t.type_text(&line));
    };
    let select = |cx: &mut VisualTestContext, path: &Path| {
        workspace.update_in(cx, |w, window, cx| w.select(path.to_path_buf(), window, cx));
        cx.run_until_parked();
    };
    let glowing = |cx: &VisualTestContext| workspace.read_with(cx, |w, _| w.glow.is_running());

    select(&mut cx, &root);
    assert!(lit(&mut cx, None));
    terminal.read_with(&cx, |t, _| {
        t.type_text(&agent_reporting("state=working:app=claude-code"))
    });
    wait_for(&mut cx, "a working flame", |cx| {
        lit(cx, Some(Heat::Working))
    });
    assert_eq!(says(&mut cx, &wt).as_deref(), Some("Claude is working"));
    assert_eq!(says(&mut cx, &root), None);

    // Folded away, it's on the project's heading.
    let row = cx.debug_bounds("flame-Working").unwrap();
    workspace.update(&mut cx, |w, cx| w.set_expanded(&root, false, cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("worktree-feat").is_none());
    assert!(cx.debug_bounds("flame-Working").unwrap().top() < row.top());
    workspace.update(&mut cx, |w, cx| w.set_expanded(&root, true, cx));

    report(&mut cx, "done");
    wait_for(&mut cx, "a flame that's done", |cx| {
        lit(cx, Some(Heat::Done))
    });
    assert!(!glowing(&cx));
    // Seen only once it's shown, in the window being used.
    cx.deactivate_window();
    select(&mut cx, &wt);
    assert!(lit(&mut cx, Some(Heat::Done)));
    cx.update(|window, _| window.activate_window());
    wait_for(&mut cx, "a quiet flame", |cx| lit(cx, Some(Heat::Quiet)));

    // One that needs you says so even while it's shown.
    report(&mut cx, "blocked");
    wait_for(&mut cx, "a flame that needs you", |cx| {
        lit(cx, Some(Heat::NeedsYou))
    });
    assert_eq!(says(&mut cx, &wt).as_deref(), Some("Claude needs you"));
    // Finished while it's shown, it's been seen.
    report(&mut cx, "working");
    wait_for(&mut cx, "work again", |cx| lit(cx, Some(Heat::Working)));
    report(&mut cx, "done");
    wait_for(&mut cx, "quiet again", |cx| lit(cx, Some(Heat::Quiet)));

    // It leaves without a word, and the next look finds it gone.
    report(&mut cx, "working");
    wait_for(&mut cx, "work once more", |cx| lit(cx, Some(Heat::Working)));
    terminal.update(&mut cx, |t, _| t.type_keys("\x03"));
    wait_for(&mut cx, "no flame", |cx| {
        cx.executor().advance_clock(Duration::from_secs(1));
        cx.run_until_parked();
        lit(cx, None)
    });
}

/// Every flame in each theme: `cargo test flame_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn flame_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, root) = repo();
    let (_other_dir, other) = repo();
    let agents = [
        ("rate-limit", "state=working:app=claude-code"),
        ("fix-explain-timeout", "state=blocked:app=claude-code"),
        ("weekly-digest-email", "state=done:app=codex"),
        ("retry-webhooks", "state=error:app=opencode"),
        ("tidy-logs", "state=idle:app=claude-code"),
    ];
    for (branch, _) in agents {
        add_worktree(&root, branch);
        fs::write(root.with_file_name(branch).join("notes.txt"), "x\n").unwrap();
    }
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(900.), px(560.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    let settle = |cx: &mut HeadlessAppContext| {
        let until = Instant::now() + Duration::from_millis(2000);
        while Instant::now() < until {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let update =
        |cx: &mut HeadlessAppContext,
         f: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| {
                window
                    .update(app, |w, window, cx| f(w, window, cx))
                    .unwrap()
            });
        };
    update(&mut cx, &mut |w, _, cx| {
        w.insert_project(root.clone(), cx);
        w.insert_project(other.clone(), cx);
    });
    settle(&mut cx);
    let mut lines = Vec::new();
    update(&mut cx, &mut |w, window, cx| {
        let path = |name: &str| {
            let mut all = w.projects.iter().flat_map(|p| &p.worktrees);
            let found = all.find(|t| t.entry.label() == name);
            found.unwrap().entry.path.clone()
        };
        lines = agents
            .iter()
            .map(|(name, report)| (path(name), agent_reporting(report)))
            .collect();
        lines.push((other.clone(), agent_reporting("state=working:app=codex")));
        let main = w.projects[0].worktrees[0].entry.path.clone();
        lines.push((main.clone(), "clear; perl -e 'sleep 60' dev\r".to_string()));
        lines.push((main, "clear\r".to_string()));
        for (path, _) in &lines {
            w.open_terminal(path, window, cx);
        }
    });
    settle(&mut cx);
    update(&mut cx, &mut |w, _, cx| {
        let mut typed: HashMap<&Path, usize> = HashMap::new();
        for (path, line) in &lines {
            let nth = typed.entry(path).or_default();
            let terminal = w.sessions[path].terminals().nth(*nth).unwrap();
            terminal.read(cx).type_text(line);
            *nth += 1;
        }
    });
    settle(&mut cx);
    let rate_limit = lines[0].0.clone();
    update(&mut cx, &mut |w, window, cx| {
        for session in w.sessions.values() {
            for view in session.terminals() {
                view.update(cx, |view, cx| view.poll_foreground(cx));
            }
        }
        w.set_expanded(&other, false, cx);
        w.select(rate_limit.clone(), window, cx);
        w.open_terminal(&rate_limit, window, cx);
    });
    settle(&mut cx);
    for theme in theme::Theme::ALL {
        update(&mut cx, &mut |w, _, cx| w.pick_theme(theme, cx));
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("flames-{}.png", theme.name())))
            .unwrap();
    }
}

/// The settings menu, then a diff, a file and a terminal in each theme.
/// `cargo test theme_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn theme_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, root) = repo();
    let code = "// Renews a session that is about to end.\nuse std::time::Duration;\n\n\
                #[derive(Debug)]\npub struct Session {\n    id: String,\n}\n\n\
                pub fn refresh(id: &str) -> Option<Session> {\n    \
                let left = Duration::from_secs(30);\n    renew(id, left)\n}\n";
    fs::write(root.join("session.rs"), code).unwrap();
    run_git(&root, &["add", "."]);
    run_git(&root, &["commit", "-q", "-m", "Add sessions"]);
    let changed = code.replace("from_secs(30)", "from_secs(60)").replace(
        "    renew(id, left)",
        "    if id.is_empty() {\n        return None;\n    }\n    renew(id, left)",
    );
    fs::write(root.join("session.rs"), changed).unwrap();
    add_worktree(&root, "feat-login");
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    let config_path = dir.path().join("config.json");
    let window = cx
        .open_window(size(px(1180.), px(560.)), move |window, cx| {
            cx.new(|cx| Workspace::new(config_path, window, cx))
        })
        .unwrap();
    let settle = |cx: &mut HeadlessAppContext| {
        let until = Instant::now() + Duration::from_millis(1500);
        while Instant::now() < until {
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let shoot = |cx: &mut HeadlessAppContext, name: String| {
        cx.update_window(window.into(), |_, window, _| window.refresh())
            .unwrap();
        cx.run_until_parked();
        cx.capture_screenshot(window.into())
            .unwrap()
            .save(out.join(format!("theme-{name}.png")))
            .unwrap();
    };
    cx.update(|app| {
        window
            .update(app, |w, _, cx| w.insert_project(root.clone(), cx))
            .unwrap()
    });
    settle(&mut cx);
    let path = cx.update(|app| {
        window
            .update(app, |w, window, cx| {
                let path = w.projects[0].worktrees[0].entry.path.clone();
                w.toggle_star(&path, cx);
                w.select(path.clone(), window, cx);
                w.open_terminal(&path, window, cx);
                path
            })
            .unwrap()
    });
    settle(&mut cx);
    cx.update(|app| {
        window
            .update(app, |w, window, cx| {
                let terminal = w.sessions[&path].terminals().next().unwrap().clone();
                // The 16 colours as text, dim and bold, some icons, and
                // characters that must not join into one.
                let line = "clear; for i in 0 1 2 3 4 5 6 7; do \
                            printf \"\\033[3${i}mcolour \\033[9${i}mbright \\033[0m\"; done; \
                            printf '\\n\\033[2mdim\\033[0m plain \\033[1mbold\\033[0m \
                            \\ue0a0 \\uf07b \\ue7a8 \\uf179 != => ->\\n'; \
                            printf '\\033[7m reversed \\033[0;39;40m plain on black '; \
                            for i in 1 2 3 4 5 6 7; do \
                            printf \"\\033[30;4${i}m black \\033[37;4${i}m white \"; done; \
                            printf '\\033[0m\\n'\n";
                terminal.read(cx).type_text(line);
                w.toggle_app_settings(window, cx);
            })
            .unwrap();
        // As a release looks when there's a newer one.
        updates::install_with(Some(std::rc::Rc::new(|| true)), app);
        updates::offer(Some("9.9.9".into()), app);
    });
    settle(&mut cx);
    for (font, name) in [
        (theme::MonoFont::JetbrainsMono, "terminal"),
        (theme::MonoFont::System, "terminal-system-font"),
    ] {
        cx.update(|app| {
            window
                .update(app, |w, _, cx| w.pick_font(font, cx))
                .unwrap()
        });
        for theme in theme::Theme::ALL {
            cx.update(|app| {
                window
                    .update(app, |w, _, cx| w.pick_theme(theme, cx))
                    .unwrap()
            });
            shoot(&mut cx, format!("{}-{name}", theme.name()));
        }
    }
    // The tabs in the sidebar, then more of them than fit.
    cx.update(|app| {
        window
            .update(app, |w, window, cx| {
                w.modal = None;
                w.pick_font(theme::MonoFont::JetbrainsMono, cx);
                w.open_review(&path, Review::Local, None, window, cx);
                w.open_file(&path, Path::new("session.rs"), window, cx);
                w.open_terminal(&path, window, cx);
                w.show_side_tabs(true, cx);
            })
            .unwrap()
    });
    settle(&mut cx);
    for theme in [theme::Theme::HeatblastDark, theme::Theme::CatppuccinLatte] {
        cx.update(|app| {
            window
                .update(app, |w, _, cx| w.pick_theme(theme, cx))
                .unwrap()
        });
        shoot(&mut cx, format!("{}-side-tabs", theme.name()));
    }
    cx.update(|app| {
        window
            .update(app, |w, window, cx| {
                for name in ["README.md", ".gitignore"] {
                    w.open_file(&path, Path::new(name), window, cx);
                }
                for _ in 0..4 {
                    w.open_terminal(&path, window, cx);
                }
            })
            .unwrap()
    });
    settle(&mut cx);
    shoot(&mut cx, "many-side-tabs".into());
    // Files with the same name, in long folders.
    cx.update(|app| {
        window
            .update(app, |w, window, cx| {
                for folder in ["session-refresh-handlers", "password-reset-handlers"] {
                    let folder = Path::new("authentication-components").join(folder);
                    fs::create_dir_all(path.join(&folder)).unwrap();
                    for name in ["index.ts", "a-long-component-name.test.tsx"] {
                        fs::write(path.join(&folder).join(name), "text\n").unwrap();
                        w.open_file(&path, &folder.join(name), window, cx);
                    }
                }
            })
            .unwrap()
    });
    settle(&mut cx);
    shoot(&mut cx, "same-name-side-tabs".into());
    // In the narrowest sidebar, with the pointer on the last one's folder.
    cx.update(|app| {
        window
            .update(app, |w, _, cx| {
                w.config.layout.left.width = Sidebar::MIN_WIDTH;
                cx.notify();
            })
            .unwrap()
    });
    settle(&mut cx);
    cx.update_window(window.into(), |_, window, cx| {
        window.dispatch_event(
            gpui::PlatformInput::MouseMove(gpui::MouseMoveEvent {
                position: gpui::point(px(130.), px(505.)),
                pressed_button: None,
                modifiers: gpui::Modifiers::none(),
            }),
            cx,
        );
    })
    .unwrap();
    for _ in 0..4 {
        settle(&mut cx);
        cx.advance_clock(Duration::from_millis(300));
    }
    shoot(&mut cx, "same-name-narrow".into());
    cx.update(|app| {
        window
            .update(app, |w, _, cx| w.show_side_tabs(false, cx))
            .unwrap()
    });
    shoot(&mut cx, "many-top-tabs".into());
    // A program that sets only the background, to each theme's text colour.
    for (theme, color) in [
        (theme::Theme::HeatblastLight, "#2e241d"),
        (theme::Theme::HeatblastDark, "#e6dfd8"),
    ] {
        cx.update(|app| {
            window
                .update(app, |w, _, cx| {
                    w.pick_theme(theme, cx);
                    let terminal = w.sessions[&path].terminals().next().unwrap().clone();
                    let line = format!("printf '\\033]11;{color}\\007'\n");
                    terminal.read(cx).type_text(&line);
                })
                .unwrap()
        });
        settle(&mut cx);
        shoot(&mut cx, format!("{}-own-background", theme.name()));
    }
    for view in ["diff", "file"] {
        cx.update(|app| {
            window
                .update(app, |w, window, cx| {
                    w.modal = None;
                    w.pick_font(theme::MonoFont::JetbrainsMono, cx);
                    if view == "diff" {
                        w.open_review(&path, Review::Local, None, window, cx);
                    } else {
                        w.open_file(&path, Path::new("session.rs"), window, cx);
                    }
                })
                .unwrap()
        });
        settle(&mut cx);
        for theme in theme::Theme::ALL {
            cx.update(|app| {
                window
                    .update(app, |w, _, cx| w.pick_theme(theme, cx))
                    .unwrap()
            });
            shoot(&mut cx, format!("{}-{view}", theme.name()));
        }
    }
}

/// Adds a worktree called `name`, on a new branch, beside the repository.
fn add_worktree(root: &Path, name: &str) {
    let path = root.with_file_name(name);
    let path = path.to_str().unwrap();
    run_git(root, &["worktree", "add", "-q", "-b", name, path]);
}

fn screen(terminal: &Entity<TerminalView>, cx: &mut VisualTestContext) -> String {
    terminal.read_with(cx, |t, _| t.screen_text())
}

fn load_project_and_saves(
    workspace: &Entity<Workspace>,
    root: &Path,
    cx: &mut VisualTestContext,
) -> PathBuf {
    if workspace.read_with(cx, |w, _| w.project(root).is_none()) {
        workspace.update(cx, |w, cx| w.insert_project(root.to_path_buf(), cx));
    }
    wait_for(cx, "the project and saved terminals to load", |cx| {
        workspace.read_with(cx, |w, _| {
            w.saves.is_loaded() && w.project(root).is_some_and(|p| p.loaded)
        })
    });
    workspace.read_with(cx, |w, _| {
        w.project(root).unwrap().worktrees[0].entry.path.clone()
    })
}

#[gpui::test]
async fn terminals_come_back_after_a_restart(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::create_dir(root.join("sub")).unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut first) = open(cx, config_path.clone());
    let workspace = window.root(&mut first).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut first);
    workspace.update_in(&mut first, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });

    // Two terminals: the first moves into a folder and prints something.
    first.dispatch_action(NewTerminal);
    first.simulate_keystrokes("c d space s u b enter");
    first.simulate_keystrokes("e c h o space m a r k e r - $ ( ( 6 * 7 ) ) enter");
    let terminal = selected_terminals(&workspace, &mut first).remove(0);
    wait_for(&mut first, "the marker", |cx| {
        screen(&terminal, cx).lines().any(|l| l == "marker-42")
    });
    wait_for(&mut first, "the shell to be in sub", |cx| {
        terminal
            .read_with(cx, |t, _| t.current_dir())
            .is_some_and(|d| d.ends_with("sub"))
    });
    first.dispatch_action(NewTerminal);
    first.dispatch_action(ActivateTab(0));
    // Each has its own shell history.
    let histories: Vec<String> = selected_terminals(&workspace, &mut first)
        .iter()
        .map(|t| t.read_with(&first, |t, _| t.history_id().unwrap().to_string()))
        .collect();
    assert_eq!(histories.len(), 2);
    assert_ne!(histories[0], histories[1]);
    let file = workspace.read_with(&first, |w, _| {
        crate::saved_terminals::file(w.saves.folder(), &worktree)
    });
    workspace.update(&mut first, |w, cx| w.save_terminals(true, cx));
    assert!(file.exists());
    // Nothing changed, so nothing is written again.
    let written = fs::metadata(&file).unwrap().modified().unwrap();
    std::thread::sleep(Duration::from_millis(20));
    workspace.update(&mut first, |w, cx| w.save_terminals(true, cx));
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), written);
    first.update(|window, _| window.remove_window());
    // Quit: the views go, and with them their hold on their histories.
    drop((terminal, workspace));
    first.run_until_parked();

    // A history no terminal names, as a closed one leaves.
    // Histories no terminal names: one a terminal closed long ago left, and
    // a recent one, as a terminal whose first save failed leaves.
    let history_folder = crate::terminal::shell_history::folder(&config_path);
    fs::write(history_folder.join("00000000000000aa"), "echo closed\n").unwrap();
    let long_ago = std::time::SystemTime::now() - Duration::from_secs(8 * 24 * 60 * 60);
    fs::File::options()
        .write(true)
        .open(history_folder.join("00000000000000aa"))
        .unwrap()
        .set_modified(long_ago)
        .unwrap();
    fs::write(history_folder.join("00000000000000bb"), "echo unsaved\n").unwrap();

    // Started again: both come back when the worktree is selected, the
    // first one shown, in its folder, with its lines above the new prompt.
    let (window, mut second) = open(cx, config_path.clone());
    let workspace = window.root(&mut second).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut second);
    // Every save read, so it goes, and the saved terminals' stay.
    wait_for(&mut second, "the closed terminal's history to go", |_| {
        !history_folder.join("00000000000000aa").exists()
    });
    assert!(history_folder.join("00000000000000bb").exists(), "recent");
    for id in &histories {
        assert!(history_folder.join(format!("{id}.claim")).exists());
    }
    assert!(selected_terminals(&workspace, &mut second).is_empty());
    workspace.update_in(&mut second, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    wait_for(&mut second, "two restored shells", |cx| {
        selected_terminals(&workspace, cx).len() == 2
    });
    let terminals = selected_terminals(&workspace, &mut second);
    assert_eq!(terminals.len(), 2);
    workspace.read_with(&second, |w, _| {
        let session = &w.sessions[&worktree];
        assert_eq!(session.active, 0);
        let numbers: Vec<usize> = session
            .items
            .iter()
            .filter_map(|item| match item {
                Item::Terminal { number, .. } => Some(*number),
                _ => None,
            })
            .collect();
        assert_eq!(numbers, [1, 2]);
        assert_eq!(session.terminals_opened, 2);
    });
    // With the same histories as before.
    let restored_histories: Vec<String> = terminals
        .iter()
        .map(|t| t.read_with(&second, |t, _| t.history_id().unwrap().to_string()))
        .collect();
    assert_eq!(restored_histories, histories);
    let restored = screen(&terminals[0], &mut second);
    assert!(restored.lines().any(|l| l == "marker-42"), "{restored}");
    // Up brings back that terminal's own last command (with zsh, whose
    // history Heatblast sets up), which prints the marker again.
    if std::env::var("SHELL").is_ok_and(|shell| shell.ends_with("/zsh")) {
        second.simulate_keystrokes("up enter");
        wait_for(&mut second, "the marker again", |cx| {
            screen(&terminals[0], cx)
                .lines()
                .filter(|l| *l == "marker-42")
                .count()
                == 2
        });
    }
    assert!(restored.contains("[Restored · "), "{restored}");
    second.simulate_keystrokes("p w d enter");
    wait_for(&mut second, "pwd to print sub", |cx| {
        screen(&terminals[0], cx)
            .lines()
            .any(|l| l.ends_with("/sub"))
    });
    // A third terminal is numbered after them.
    second.dispatch_action(NewTerminal);
    workspace.read_with(&second, |w, _| {
        assert_eq!(w.sessions[&worktree].terminals_opened, 3)
    });
    // It has a history of its own.
    let all: std::collections::HashSet<String> = selected_terminals(&workspace, &mut second)
        .iter()
        .map(|t| t.read_with(&second, |t, _| t.history_id().unwrap().to_string()))
        .collect();
    assert_eq!(all.len(), 3);

    // Closing every terminal removes the file.
    wait_for(&mut second, "the shells to be idle", |cx| {
        selected_terminals(&workspace, cx)
            .iter()
            .all(|t| t.read_with(cx, |t, _| !t.has_running_process()))
    });
    for _ in 0..3 {
        second.dispatch_action(CloseTab);
    }
    wait_for(&mut second, "the terminals to close", |cx| {
        selected_terminals(&workspace, cx).is_empty()
    });
    workspace.update(&mut second, |w, cx| w.save_terminals(true, cx));
    assert!(!file.exists());
}

#[gpui::test]
async fn saved_terminals_are_left_alone_until_visited_and_pruned_once_gone(
    cx: &mut TestAppContext,
) {
    use crate::saved_terminals::{self as saved, SavedTerminal, SavedWorktree};
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let folder = saved::folder(&config_path);
    let main = root.canonicalize().unwrap();
    let saved_for = |path: &Path, project: &Path, cwd: Option<PathBuf>| SavedWorktree {
        version: saved::VERSION,
        path: path.to_path_buf(),
        project: project.to_path_buf(),
        saved_at: 1_797_000_000,
        shown: None,
        split: None,
        terminals: vec![SavedTerminal {
            history: None,
            number: 4,
            cwd,
            lines: "\x1b[0;32mold output\x1b[0m\r\n".into(),
            running: None,
        }],
    };
    // The main worktree, whose terminal was in a folder since deleted; a
    // worktree of this project that's gone; and one of another project.
    saved::save(&folder, &saved_for(&main, &main, Some(main.join("gone")))).unwrap();
    let missing = dir.path().join("missing-worktree");
    saved::save(&folder, &saved_for(&missing, &main, None)).unwrap();
    let elsewhere = dir.path().join("elsewhere");
    saved::save(&folder, &saved_for(&elsewhere, Path::new("/other"), None)).unwrap();
    let before = fs::read(saved::file(&folder, &main)).unwrap();

    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    assert!(same_path(&worktree, &main));
    let worktree = main.clone();

    // Once the project loads, the gone worktree's file goes; the other
    // project's stays, since that project never loaded here.
    wait_for(&mut cx, "the gone worktree's file to go", |_| {
        !saved::file(&folder, &missing).exists()
    });
    assert!(saved::file(&folder, &elsewhere).exists());

    // Not visited: saving leaves its file as it was.
    workspace.update(&mut cx, |w, cx| w.save_terminals(true, cx));
    assert_eq!(fs::read(saved::file(&folder, &main)).unwrap(), before);

    // A focus change during restoration belongs to the user: here to the
    // file tree. (A view that isn't drawn can't keep the keyboard: the
    // workspace takes it back.)
    let other = workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
        let other = w.sessions[&worktree]
            .tree
            .as_ref()
            .unwrap()
            .0
            .focus_handle(cx);
        window.focus(&other, cx);
        other
    });
    wait_for(&mut cx, "restored shell", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    let shown = screen(&terminal, &mut cx);
    assert!(cx.update(|window, _| other.is_focused(window)));
    assert!(shown.contains("old output"), "{shown}");
    assert!(
        shown.contains("gone, so this starts in the worktree's folder"),
        "{shown}"
    );
    wait_for(&mut cx, "the shell to start in the worktree", |cx| {
        terminal
            .read_with(cx, |t, _| t.current_dir())
            .is_some_and(|d| same_path(&d, &main))
    });
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.sessions[&worktree].terminals_opened, 4)
    });
}

#[gpui::test]
async fn tampered_lines_are_not_shown(cx: &mut TestAppContext) {
    use crate::saved_terminals::{self as saved, SavedTerminal, SavedWorktree};
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let main = root.canonicalize().unwrap();
    let worktree = SavedWorktree {
        version: saved::VERSION,
        path: main.clone(),
        project: main.clone(),
        saved_at: 1_797_000_000,
        shown: Some(0),
        split: None,
        terminals: vec![SavedTerminal {
            history: None,
            number: 1,
            cwd: None,
            // Asks the terminal where its cursor is, which would type the
            // answer into the shell.
            lines: "evil\x1b[6n\r\n".into(),
            running: None,
        }],
    };
    saved::save(&saved::folder(&config_path), &worktree).unwrap();
    let (window, mut cx) = open(cx, config_path);
    let workspace = window.root(&mut cx).unwrap();
    load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| w.select(main.clone(), window, cx));
    wait_for(&mut cx, "restored shell", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    let shown = screen(&terminal, &mut cx);
    assert!(!shown.contains("evil"), "{shown}");
    assert!(shown.contains("[Restored · "), "{shown}");
}

#[gpui::test]
async fn what_was_running_is_saved_and_typed_back(cx: &mut TestAppContext) {
    use crate::agents::Running;
    use crate::saved_terminals as saved;
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut first) = open(cx, config_path.clone());
    let workspace = window.root(&mut first).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut first);
    workspace.update_in(&mut first, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    first.dispatch_action(NewTerminal);
    let terminal = selected_terminals(&workspace, &mut first).remove(0);
    first.simulate_keystrokes(
        "p e r l space - e space ' s l e e p space 3 0 ' space r e s t o r e d enter",
    );
    let want = Running::Command {
        line: "perl -e 'sleep 30' restored".into(),
    };
    wait_for(&mut first, "perl to be in the foreground", |cx| {
        terminal.update(cx, |t, cx| t.running_to_save(cx)) == Some(want.clone())
    });
    workspace.update(&mut first, |w, cx| w.save_terminals(true, cx));
    let folder = saved::folder(&config_path);
    let loaded = saved::load_all(&folder);
    assert_eq!(loaded[&worktree].terminals[0].running, Some(want.clone()));
    first.update(|window, _| window.remove_window());
    first.run_until_parked();

    // Restored: the note says what ran, and it's at the prompt, not running.
    let (window, mut second) = open(cx, config_path);
    let workspace = window.root(&mut second).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut second);
    workspace.update_in(&mut second, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    wait_for(&mut second, "restored shell", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut second).remove(0);
    let typed = "perl -e 'sleep 30' restored";
    wait_for(&mut second, "the command at the prompt", |cx| {
        screen(&terminal, cx)
            .lines()
            .any(|l| l.ends_with(typed) && !l.starts_with(typed))
    });
    let shown = screen(&terminal, &mut second);
    assert!(
        shown.contains("perl -e 'sleep 30' restored was running]"),
        "{shown}"
    );
    // Not run: the shell is still in the foreground.
    std::thread::sleep(Duration::from_millis(300));
    second.run_until_parked();
    assert!(terminal.read_with(&second, |t, _| t.foreground().is_none()));
    // Quitting again before Enter keeps it.
    assert_eq!(
        terminal.update(&mut second, |t, cx| t.running_to_save(cx)),
        Some(want)
    );
}

/// A wrapper that ends in `exec`, as version managers' are, becomes the
/// program it starts: the same process, started at the same time, and here
/// of the same name. A session looked up for the wrapper isn't the new
/// program's.
#[cfg(unix)]
#[gpui::test]
async fn an_agent_a_wrapper_becomes_is_noticed(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    cx.dispatch_action(NewTerminal);
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);

    let script = |folder: &str, text: &str| {
        let path = dir.path().join(folder).join("claude");
        fs::create_dir(path.parent().unwrap()).unwrap();
        fs::write(&path, text).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    };
    let quoted = |path: &Path| {
        shlex::try_quote(path.to_str().unwrap())
            .unwrap()
            .into_owned()
    };
    let agent = script("agent", "#!/bin/sh\nread _\n");
    let wrapper = script(
        "wrapper",
        &format!("#!/bin/sh\nread _\nexec {}\n", quoted(&agent)),
    );
    // The program in the foreground, once it's the script at `path`.
    let runs = |path: &Path, cx: &mut VisualTestContext| {
        terminal.update(cx, |t, cx| {
            t.poll_foreground(cx);
            let process = &t.foreground()?.process;
            let is_it = process.argv.iter().any(|word| word == path.as_os_str());
            is_it.then_some(process.id)
        })
    };
    let session = |cx: &mut VisualTestContext| {
        terminal.read_with(cx, |t, _| {
            match t.foreground().and_then(|f| f.running.as_ref()) {
                Some(crate::agents::Running::Agent { session, .. }) => session.clone(),
                other => panic!("not an agent: {other:?}"),
            }
        })
    };

    wait_for(&mut cx, "the shell's line editor", |cx| {
        terminal.read_with(cx, |t, _| t.is_ready_for_input())
    });
    let line = format!("{}\r", quoted(&wrapper));
    terminal.read_with(&cx, |t, _| t.type_text(&line));
    wait_for(&mut cx, "the wrapper", |cx| runs(&wrapper, cx).is_some());
    let looked_up = runs(&wrapper, &mut cx).unwrap();
    terminal.read_with(&cx, |t, _| t.type_text("\r"));
    wait_for(&mut cx, "the agent", |cx| runs(&agent, cx).is_some());
    let program = runs(&agent, &mut cx).unwrap();
    assert_eq!(
        (program.pid, program.started),
        (looked_up.pid, looked_up.started)
    );

    // The wrapper's lookup ends late, then the agent's own.
    let id = "4f1e2d3c-1111-2222-3333-444455556666";
    terminal.update(&mut cx, |t, _| t.set_session(looked_up, id.into()));
    assert_eq!(session(&mut cx), None);
    terminal.update(&mut cx, |t, _| t.set_session(program, id.into()));
    assert_eq!(session(&mut cx).as_deref(), Some(id));
    terminal.read_with(&cx, |t, _| t.type_text("\x03"));
}

/// A process named `claude`, with its own Claude home, gets the transcript
/// written since it started. The test binary stands in for Claude, linked
/// as `claude`, since macOS hides its own programs' environment.
#[cfg(unix)]
#[gpui::test]
async fn an_agents_session_is_found_from_its_files(cx: &mut TestAppContext) {
    use crate::agents::{Agent, Running};
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path);
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx)
    });
    cx.dispatch_action(NewTerminal);
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);

    let bin = dir.path().join("bin");
    fs::create_dir(&bin).unwrap();
    std::os::unix::fs::symlink(std::env::current_exe().unwrap(), bin.join("claude")).unwrap();
    let home = dir.path().join("claude-home");
    let command = format!(
        "CLAUDE_CONFIG_DIR={} HEATBLAST_SLEEPER=1 {} --ignored --exact agents::tests::sleeper_for_tests\r",
        shlex::try_quote(home.to_str().unwrap()).unwrap(),
        shlex::try_quote(bin.join("claude").to_str().unwrap()).unwrap(),
    );
    wait_for(&mut cx, "the shell's line editor", |cx| {
        terminal.read_with(cx, |t, _| t.is_ready_for_input())
    });
    terminal.read_with(&cx, |t, _| t.type_text(&command));
    wait_for(&mut cx, "claude to be in the foreground", |cx| {
        terminal.update(cx, |t, cx| {
            t.poll_foreground(cx);
            t.foreground()
                .and_then(|f| f.running.as_ref())
                .is_some_and(|r| {
                    matches!(
                        r,
                        Running::Agent {
                            agent: Agent::Claude,
                            ..
                        }
                    )
                })
        })
    });

    // Its transcript, written after it started, in its project folder.
    let cwd = terminal
        .read_with(&cx, |t, _| t.foreground().map(|f| f.process.id.pid))
        .and_then(crate::terminal::foreground::current_dir)
        .unwrap();
    let project = crate::agents::claude_project_dir(&home, &cwd).unwrap();
    fs::create_dir_all(&project).unwrap();
    let id = "4f1e2d3c-1111-2222-3333-444455556666";
    fs::write(project.join(format!("{id}.jsonl")), "{}\n").unwrap();

    let done = workspace.read_with(&cx, |w, _| w.agent_watch.lookups_done);
    workspace.update(&mut cx, |w, cx| w.watch_agents(cx));
    wait_for(&mut cx, "the lookup", |cx| {
        workspace.read_with(cx, |w, _| w.agent_watch.lookups_done > done)
    });
    assert_eq!(
        terminal.update(&mut cx, |t, cx| t.running_to_save(cx)),
        Some(Running::Agent {
            agent: Agent::Claude,
            session: Some(id.into()),
            flags: Vec::new(),
            home: Some(home.to_str().unwrap().into()),
            // Started by its path, so it comes back by it.
            program: Some(bin.join("claude").to_str().unwrap().into()),
            interpreter: None,
        })
    );
    terminal.read_with(&cx, |t, _| t.type_text("\x03"));
}

#[test]
fn a_partial_file_keeps_its_section_when_scrolling_and_review_errors_stay_local() {
    use scm_panel::PanelRow;
    let mut session = Session::new();
    let path = PathBuf::from("file");
    let file = FileDiff::new(path.clone(), FileStatus::Modified);
    session.local.files = Arc::new(vec![file.clone(), file]);
    session.local.staged = 1;
    let mut anchor = ScrollAnchor {
        file: path,
        staged: false,
        row: 0,
        top: gpui::ListOffset::default(),
    };
    assert_eq!(anchored_file(&session.local, &anchor), Some(1));
    anchor.staged = true;
    assert_eq!(anchored_file(&session.local, &anchor), Some(0));
    session.diff.load = Load::Failed("comparison failed".into());
    session.rebuild_panel();
    for file in 0..2 {
        assert!(
            session
                .scm
                .rows
                .contains(&PanelRow::File { file, depth: 0 })
        );
    }
    assert!(
        session
            .scm
            .rows
            .contains(&PanelRow::Empty("comparison failed".into()))
    );
}

#[gpui::test]
async fn failed_shell_restore_survives_a_save(cx: &mut TestAppContext) {
    use crate::saved_terminals as saved;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing");
    let config = dir.path().join("config.json");
    let folder = saved::folder(&config);
    let tab = saved::SavedTerminal {
        history: None,
        number: 2,
        cwd: None,
        running: None,
        lines: "keep me".into(),
    };
    saved::save(
        &folder,
        &saved::SavedWorktree {
            version: saved::VERSION,
            path: path.clone(),
            project: path.clone(),
            saved_at: 0,
            shown: Some(0),
            split: None,
            terminals: vec![tab.clone()],
        },
    )
    .unwrap();
    let (window, mut cx) = open(cx, config);
    let workspace = window.root(&mut cx).unwrap();
    wait_for(&mut cx, "saves", |cx| {
        workspace.read_with(cx, |w, _| w.saves.is_loaded())
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.restore_terminals(&path, window, cx);
        w.save_terminals(true, cx);
    });
    assert_eq!(
        saved::load_all(&folder)[&path].terminals.as_slice(),
        std::slice::from_ref(&tab)
    );
    wait_for(&mut cx, "restore error", |cx| {
        workspace.read_with(cx, |w, _| {
            w.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("Couldn't restore"))
        })
    });
    workspace.update(&mut cx, |w, cx| w.save_terminals(true, cx));
    assert_eq!(saved::load_all(&folder)[&path].terminals, [tab]);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.manage_failed_restores(&path, window, cx)
    });
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(workspace.read_with(&cx, |w, _| w.failed_restores(&path)), 1);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.manage_failed_restores(&path, window, cx)
    });
    cx.simulate_prompt_answer("Forget Saved Tabs");
    wait_for(&mut cx, "explicitly forgotten tabs", |_| {
        !saved::file(&folder, &path).exists()
    });
}

#[gpui::test]
async fn quitting_while_restoring_keeps_old_and_new_tabs(cx: &mut TestAppContext) {
    use crate::saved_terminals as saved;
    let (dir, root) = repo();
    let config = dir.path().join("config.json");
    let folder = saved::folder(&config);
    let path = root.canonicalize().unwrap();
    let old = saved::SavedTerminal {
        history: None,
        number: 4,
        cwd: None,
        running: None,
        lines: "old shell".into(),
    };
    saved::save(
        &folder,
        &saved::SavedWorktree {
            version: saved::VERSION,
            path: path.clone(),
            project: path.clone(),
            saved_at: 0,
            shown: Some(0),
            split: None,
            terminals: vec![old.clone()],
        },
    )
    .unwrap();
    let (window, mut cx) = open(cx, config);
    let workspace = window.root(&mut cx).unwrap();
    load_project_and_saves(&workspace, &root, &mut cx);
    // A new terminal added while the old one is still being restored.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(path.clone(), window, cx);
        let shell = crate::terminal::spawn(&path, None).unwrap();
        w.attach_new_terminal(&path, Place::Here, shell, window, cx);
        w.save_terminals(true, cx);
    });
    let loaded = saved::load_all(&folder);
    let state = &loaded[&path];
    assert_eq!(state.terminals.len(), 2);
    assert_eq!(state.terminals[0], old);
    assert_eq!(state.terminals[1].number, 5);
    assert_eq!(state.shown, Some(1));
}

#[gpui::test]
async fn a_failed_restore_can_be_retried_after_a_folder_returns(cx: &mut TestAppContext) {
    use crate::saved_terminals as saved;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("offline");
    let config = dir.path().join("config.json");
    saved::save(
        &saved::folder(&config),
        &saved::SavedWorktree {
            version: saved::VERSION,
            path: root.clone(),
            project: root.clone(),
            saved_at: 0,
            shown: None,
            split: None,
            terminals: vec![saved::SavedTerminal {
                history: None,
                number: 1,
                cwd: None,
                running: None,
                lines: "retained text\r\n".into(),
            }],
        },
    )
    .unwrap();
    let (window, mut cx) = open(cx, config);
    let workspace = window.root(&mut cx).unwrap();
    wait_for(&mut cx, "saves loaded", |cx| {
        workspace.read_with(cx, |w, _| w.saves.is_loaded())
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.restore_terminals(&root, window, cx)
    });
    wait_for(&mut cx, "failed restore", |cx| {
        workspace.read_with(cx, |w, _| w.failed_restores(&root) == 1)
    });
    fs::create_dir(&root).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.manage_failed_restores(&root, window, cx)
    });
    cx.simulate_prompt_answer("Retry");
    wait_for(&mut cx, "retry", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&root].terminals().count() == 1)
    });
    workspace.read_with(&cx, |w, cx| {
        assert_eq!(w.failed_restores(&root), 0);
        assert!(
            w.sessions[&root]
                .terminals()
                .next()
                .unwrap()
                .read(cx)
                .screen_text()
                .contains("retained text")
        );
    });
}

#[gpui::test]
async fn failing_to_watch_folders_hides_no_other_message(cx: &mut TestAppContext) {
    let (dir, _root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, _| {
        w.watch_failed = false;
        w.show_error("Couldn't load saved terminals.");
        w.watch_failed(&notify::Error::generic("no watcher"));
        let text = w.notice.as_ref().unwrap().text.clone();
        assert!(text.starts_with("Couldn't load saved terminals. Heatblast can't watch"));
        // Said once.
        w.watch_failed(&notify::Error::generic("no watcher"));
        assert_eq!(w.notice.as_ref().unwrap().text, text);
    });
}

#[gpui::test]
async fn corrupt_terminal_save_is_reported_and_replaced_after_opening_a_shell(
    cx: &mut TestAppContext,
) {
    use crate::saved_terminals as saved;
    let (dir, root) = repo();
    let config = dir.path().join("config.json");
    let folder = saved::folder(&config);
    fs::create_dir(&folder).unwrap();
    let path = saved::file(&folder, &root);
    fs::write(&path, b"{broken").unwrap();
    // A history the broken save may name is kept.
    let histories = crate::terminal::shell_history::folder(&config);
    fs::create_dir(&histories).unwrap();
    fs::write(histories.join("00000000000000aa"), "echo kept\n").unwrap();
    let (window, mut cx) = open(cx, config);
    let workspace = window.root(&mut cx).unwrap();
    load_project_and_saves(&workspace, &root, &mut cx);
    cx.run_until_parked();
    assert!(histories.join("00000000000000aa").exists());
    workspace.update_in(&mut cx, |w, window, cx| {
        assert!(
            w.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("Couldn't load saved terminals"))
        );
        w.select(root.clone(), window, cx);
        w.open_terminal(&root, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    workspace.update_in(&mut cx, |w, _, cx| {
        w.save_terminals(true, cx);
        assert!(w.notice.as_ref().is_some_and(|n| n.text.contains(".bad")));
    });
    assert_eq!(saved::load_all(&folder)[&root].terminals.len(), 1);
}

/// A terminal file for `worktree` in `root`'s project, as a past run saved.
fn saved_terminals_of(root: &Path, worktree: &Path) -> crate::saved_terminals::SavedWorktree {
    crate::saved_terminals::SavedWorktree {
        version: crate::saved_terminals::VERSION,
        path: worktree.to_path_buf(),
        project: root.to_path_buf(),
        saved_at: 0,
        shown: None,
        split: None,
        terminals: Vec::new(),
    }
}

/// Deleting a worktree's saved terminals doesn't wait, on the UI thread,
/// for a background save that holds the files' lock while syncing them.
#[gpui::test]
async fn forgetting_saved_terminals_never_waits_for_a_save(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let worktree = load_project_and_saves(&workspace, &root, &mut cx);
    let (folder, lock) = workspace.read_with(&cx, |w, _| {
        (w.saves.folder().to_path_buf(), w.saves.write_lock())
    });
    crate::saved_terminals::save(&folder, &saved_terminals_of(&root, &worktree)).unwrap();
    let file = crate::saved_terminals::file(&folder, &worktree);
    assert!(file.exists());

    // A slow save holds the lock, until told to stop or for 3 s at most.
    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let _guard = lock.lock().unwrap();
        held_tx.send(()).unwrap();
        let _ = release_rx.recv_timeout(Duration::from_secs(3));
    });
    held_rx.recv().unwrap();
    let started = Instant::now();
    workspace.update(&mut cx, |w, cx| w.forget_saved_terminals(&worktree, cx));
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the UI thread waited {:?}",
        started.elapsed()
    );
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    wait_for(&mut cx, "the file to go", |_| !file.exists());
}

/// A worktree Git no longer lists loses its saved terminals once its
/// folder is gone, but not while the disk it's on isn't mounted.
#[gpui::test]
async fn saved_terminals_on_a_disk_not_mounted_are_kept(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let folder = crate::saved_terminals::folder(&config_path);
    let deleted = dir.path().join("deleted");
    // As `/Volumes/External/app-feat` looks with the disk unplugged.
    let unplugged = dir.path().join("External/app-feat");
    for worktree in [&deleted, &unplugged] {
        crate::saved_terminals::save(&folder, &saved_terminals_of(&root, worktree)).unwrap();
    }
    let (window, mut cx) = open(cx, config_path);
    let workspace = window.root(&mut cx).unwrap();
    load_project_and_saves(&workspace, &root, &mut cx);
    let file = |worktree: &Path| crate::saved_terminals::file(&folder, worktree);
    wait_for(&mut cx, "the deleted worktree's file to go", |_| {
        !file(&deleted).exists()
    });
    cx.run_until_parked();
    assert!(file(&unplugged).exists());
}

/// Opens the Changes tab of `root`'s only worktree, once `changed` holds.
fn open_changes_of(
    cx: &mut TestAppContext,
    what: &str,
    changed: impl Fn(&(Vec<String>, Vec<String>)) -> bool,
) -> (
    tempfile::TempDir,
    PathBuf,
    Entity<Workspace>,
    PathBuf,
    VisualTestContext,
) {
    let (dir, root) = repo();
    let lines: String = (0..30).map(|i| format!("line {i}\n")).collect();
    fs::write(root.join("f.txt"), &lines).unwrap();
    run_git(&root, &["add", "f.txt"]);
    run_git(&root, &["commit", "-qm", "f"]);
    fs::write(
        root.join("f.txt"),
        lines.replace("line 25\n", "twenty-five\n"),
    )
    .unwrap();
    fs::write(root.join("new.txt"), "new\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let worktree = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(worktree.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    cx.dispatch_action(ShowChanges);
    wait_for(&mut cx, what, |cx| {
        local_parts(&workspace, &worktree, cx).is_some_and(|parts| changed(&parts))
    });
    (dir, root, workspace, worktree, cx)
}

#[gpui::test]
async fn a_hunk_click_acts_on_the_hunk_drawn_after_a_reload_moves_it(cx: &mut TestAppContext) {
    let (_dir, root, workspace, worktree, mut cx) =
        open_changes_of(cx, "the edit", |(_, unstaged)| unstaged.len() == 2);
    // The twenty-five hunk, as a button and its row draw it.
    let (clicked, row_id) = workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        let f = local
            .files
            .iter()
            .position(|f| f.path == Path::new("f.txt"))
            .unwrap();
        assert_eq!(local.files[f].hunks.len(), 1);
        let row = local
            .rows
            .iter()
            .position(|row| matches!(row, Row::Hunk(rf, 0) if *rf == f))
            .unwrap();
        (
            scm_panel::HunkId::at(local, f, 0).unwrap(),
            scm_panel::diff_row_id(local, &local.rows[row]),
        )
    });

    // An agent edits above it, the same number of lines, and adds a file
    // that sorts first: a new hunk and new rows come before the one drawn.
    let lines: String = (0..30).map(|i| format!("line {i}\n")).collect();
    fs::write(
        root.join("f.txt"),
        lines
            .replace("line 2\n", "two\n")
            .replace("line 25\n", "twenty-five\n"),
    )
    .unwrap();
    fs::write(root.join("a.txt"), "a\n").unwrap();
    workspace.update(&mut cx, |w, cx| w.load_diff(&worktree, cx));
    wait_for(&mut cx, "the agent's edits", |cx| {
        local_parts(&workspace, &worktree, cx).is_some_and(|(_, unstaged)| unstaged.len() == 3)
    });
    workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        let (file, h) = clicked.find(local).unwrap();
        assert_eq!((file.path.as_path(), h), (Path::new("f.txt"), 1));
        // Its row has the same id where it is now, and a row now where it
        // was has another, so a held press can't finish on that row.
        let f = local
            .files
            .iter()
            .position(|f| f.path == file.path)
            .unwrap();
        let now = local
            .rows
            .iter()
            .find(|row| matches!(row, Row::Hunk(rf, 1) if *rf == f))
            .unwrap();
        assert_eq!(scm_panel::diff_row_id(local, now), row_id);
        assert!(
            local
                .rows
                .iter()
                .filter(|row| scm_panel::diff_row_id(local, row) == row_id)
                .count()
                == 1
        );
    });

    // Picking a line and staging land on the hunk clicked, not the one now
    // in its place.
    let added = workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        let (file, h) = clicked.find(local).unwrap();
        file.hunks[h]
            .lines
            .iter()
            .position(|l| l.kind == LineKind::Added)
            .unwrap()
    });
    workspace.update(&mut cx, |w, cx| {
        w.pick_line(&worktree, &clicked, added, false, cx)
    });
    workspace.read_with(&cx, |w, _| {
        let picked = w.sessions[&worktree].scm.picked.clone().unwrap();
        assert_eq!(picked.hunk, clicked);
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.act_on_hunk(
            &worktree,
            &clicked,
            crate::scm::HunkAction::Stage,
            window,
            cx,
        )
    });
    wait_for(&mut cx, "the hunk staged", |cx| {
        local_parts(&workspace, &worktree, cx).is_some_and(|(staged, _)| staged.len() == 1)
    });
    let staged = run_git_output(&root, &["diff", "--cached"]);
    assert!(
        staged.contains("+twenty-five") && !staged.contains("+two"),
        "{staged}"
    );

    // A hunk that's gone, or reads differently now, is left alone.
    let gone = workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&worktree].local;
        let f = local
            .files
            .iter()
            .rposition(|f| f.path == Path::new("f.txt"))
            .unwrap();
        scm_panel::HunkId::at(local, f, 0).unwrap()
    });
    fs::write(
        root.join("f.txt"),
        lines
            .replace("line 2\n", "TWO\n")
            .replace("line 25\n", "twenty-five\n"),
    )
    .unwrap();
    workspace.update(&mut cx, |w, cx| w.load_diff(&worktree, cx));
    wait_for(&mut cx, "the agent's second edit", |cx| {
        workspace.read_with(cx, |w, _| gone.find(&w.sessions[&worktree].local).is_none())
            && local_parts(&workspace, &worktree, cx).is_some()
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.pick_line(&worktree, &gone, 1, false, cx);
        w.act_on_hunk(&worktree, &gone, crate::scm::HunkAction::Stage, window, cx);
        let session = &w.sessions[&worktree];
        assert!(!session.scm.running && session.scm.queued() == 0);
        assert!(session.scm.picked.is_none());
    });
    assert_eq!(run_git_output(&root, &["diff", "--cached"]), staged);
}

#[gpui::test]
async fn a_discard_is_dropped_if_its_file_changed_while_asking(cx: &mut TestAppContext) {
    use scm_panel::{Part, Target, Verb};
    let (_dir, root, workspace, worktree, mut cx) =
        open_changes_of(cx, "the new file", |(_, unstaged)| {
            unstaged.contains(&"new.txt".to_string())
        });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.act(
            &worktree,
            Part::Unstaged,
            Target::File("new.txt".into()),
            Verb::Discard,
            window,
            cx,
        )
    });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());
    // While the prompt is up, an agent stages the file it would delete.
    run_git(&root, &["add", "new.txt"]);
    workspace.update(&mut cx, |w, cx| w.load_diff(&worktree, cx));
    wait_for(&mut cx, "new.txt staged", |cx| {
        local_parts(&workspace, &worktree, cx)
            .is_some_and(|(staged, _)| staged.contains(&"new.txt".to_string()))
    });
    cx.simulate_prompt_answer(&format!("Move to {}", crate::file_ops::TRASH));
    cx.run_until_parked();
    assert!(root.join("new.txt").exists());
    workspace.read_with(&cx, |w, _| {
        assert!(
            w.notice
                .as_ref()
                .is_some_and(|n| n.text.contains("changed since it was shown"))
        );
    });
}

#[test]
fn panel_rows_are_known_by_their_file_not_their_place() {
    let session = |files: &[&str]| {
        let mut session = Session::new();
        session.local.files = Arc::new(files.iter().map(|f| FileDiff::named(f)).collect());
        session.local.staged = 0;
        session
    };
    let before = session(&["b.txt"]);
    let after = session(&["a.txt", "b.txt"]);
    let key = |s: &Session, file| {
        scm_panel::panel_row_key(s, &scm_panel::PanelRow::File { file, depth: 0 })
    };
    // The row that was at place 0 keeps its key at place 1, and place 0's
    // key is now another file's, so a press there can't finish on it.
    assert_eq!(key(&before, 0), key(&after, 1));
    assert_ne!(key(&before, 0), key(&after, 0));
}

/// From the review of 21 December. A click on a file leaves the keyboard
/// in the tree; once the tree isn't drawn, GPUI sent keys to the window's
/// root only, above the workspace's actions. Cmd-T and Cmd-W did nothing,
/// and Cmd-Q reached only the app-wide handler, which couldn't reach the
/// window and quit without asking.
#[gpui::test]
async fn shortcuts_and_quit_still_work_when_the_focused_view_is_hidden(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("notes.txt"), "one\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    cx.update(|window, _| window.activate_window());
    // As main.rs registers it.
    cx.update(|_, cx| {
        cx.on_action(|_: &Quit, cx| crate::quit_from_anywhere(cx));
    });
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let tree = workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
        w.sessions[&main].tree.as_ref().unwrap().0.clone()
    });
    cx.run_until_parked();
    let tabs =
        |cx: &mut VisualTestContext| workspace.read_with(cx, |w, _| w.sessions[&main].items.len());
    let focus_tree = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| w.show_panel(Panel::Files, window, cx));
        cx.run_until_parked();
        tree.update_in(cx, |tree, window, cx| {
            window.focus(&tree.focus_handle(cx), cx)
        });
        cx.run_until_parked();
    };
    let tree_focused = |cx: &mut VisualTestContext| {
        cx.update(|window, cx| tree.read(cx).focus_handle(cx).contains_focused(window, cx))
    };

    // The tree hidden by showing History: Cmd-T opens a terminal.
    focus_tree(&mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::History, window, cx)
    });
    cx.run_until_parked();
    assert!(!tree_focused(&mut cx));
    cx.simulate_keystrokes("cmd-t");
    wait_for(&mut cx, "Cmd-T's terminal", |cx| tabs(cx) == 1);

    // The tree hidden with the right sidebar: Cmd-W closes the tab.
    focus_tree(&mut cx);
    assert!(tree_focused(&mut cx));
    cx.simulate_keystrokes("cmd-alt-b");
    cx.run_until_parked();
    assert!(!workspace.read_with(&cx, |w, _| w.config.layout.right.open));
    cx.simulate_keystrokes("cmd-w");
    wait_for(&mut cx, "Cmd-W to close the tab", |cx| tabs(cx) == 0);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.toggle_sidebar(Edge::Right, window, cx)
    });

    // A file with unsaved edits, and the keyboard in the hidden tree again:
    // Cmd-Q asks.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_file(&main, Path::new("notes.txt"), window, cx)
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&main].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    wait_for(&mut cx, "notes.txt to load", |cx| {
        editor.read_with(cx, |e, _| e.state()).is_some()
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| state.update(cx, |s, cx| s.focus(window, cx)));
    cx.simulate_input("y");
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
    focus_tree(&mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.show_panel(Panel::History, window, cx)
    });
    cx.run_until_parked();
    cx.simulate_keystrokes("cmd-q");
    cx.run_until_parked();
    assert!(cx.has_pending_prompt(), "Cmd-Q must ask, not quit");
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!workspace.read_with(&cx, |w, _| w.quit_confirmed));

    // The app-wide handler, run while GPUI has the window checked out, as
    // when the workspace's own handler isn't reached: it asks too.
    cx.update(|_, cx| crate::quit_from_anywhere(cx));
    cx.run_until_parked();
    assert!(
        cx.has_pending_prompt(),
        "the app-wide Quit must ask, not quit"
    );
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(!workspace.read_with(&cx, |w, _| w.quit_confirmed));
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
}

/// From the review of 21 December: the field drops control characters,
/// so a rename's selection measured on the raw name ended inside `日` and
/// the first key typed crashed the app; and Enter without typing renamed
/// `a<Tab>b.txt` to `ab.txt`.
#[gpui::test]
async fn renaming_a_name_with_control_characters(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join("\t\ta.日本"), "one\n").unwrap();
    fs::write(root.join("a\tb.txt"), "two\n").unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    cx.update(|window, _| window.activate_window());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let tree = workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.show_panel(Panel::Files, window, cx);
        w.sessions[&main].tree.as_ref().unwrap().0.clone()
    });
    wait_for(&mut cx, "the tree", |cx| {
        tree.read_with(cx, |t, _| t.outline().contains(&"a\tb.txt".to_string()))
    });
    let field = |cx: &mut VisualTestContext| tree.read_with(cx, |t, cx| t.editing(cx));
    let rename = |name: &str, cx: &mut VisualTestContext| {
        tree.update_in(cx, |t, window, cx| {
            window.focus(&t.focus_handle(cx), cx);
            t.select(Some(name));
            t.start_rename(window, cx);
        });
    };

    // Enter without typing leaves the name alone.
    rename("a\tb.txt", &mut cx);
    assert_eq!(field(&mut cx), Some(("ab.txt".into(), "ab".into(), None)));
    cx.simulate_keystrokes("enter");
    cx.run_until_parked();
    assert!(field(&mut cx).is_none());
    assert!(main.join("a\tb.txt").is_file());
    assert!(!main.join("ab.txt").exists());

    // The name is picked up to its extension, and typing replaces it.
    rename("\t\ta.日本", &mut cx);
    assert_eq!(field(&mut cx), Some(("a.日本".into(), "a".into(), None)));
    cx.simulate_input("x");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the rename", |_| main.join("x.日本").is_file());
    assert!(!main.join("\t\ta.日本").exists());
}

/// A worktree beside the repository, on a new branch, as an agent makes
/// one; the project loaded with it, and its path as Git lists it.
fn load_with_worktree(
    cx: &mut TestAppContext,
    dir: &tempfile::TempDir,
    root: &Path,
    name: &str,
) -> (Entity<Workspace>, VisualTestContext, PathBuf) {
    let outside = root.parent().unwrap().join(name);
    run_git(
        root,
        &[
            "worktree",
            "add",
            "-q",
            "-b",
            name,
            outside.to_str().unwrap(),
        ],
    );
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.to_path_buf(), cx));
    wait_for(&mut cx, "both worktrees", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });
    let path = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[1].entry.path.clone());
    (workspace, cx, path)
}

/// What the Delete Worktree dialog names, a line each, if it's open.
fn delete_dialog(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Option<String> {
    workspace.read_with(cx, |w, _| match &w.modal {
        Some(Modal::DeleteWorktree {
            folder,
            ignored,
            stops,
            ..
        }) => {
            let mut lines = vec![folder.clone()];
            lines.extend(ignored.iter().chain(stops).cloned());
            Some(lines.join("\n"))
        }
        _ => None,
    })
}

/// Waits for the Delete Worktree dialog and presses `key` in it: "enter"
/// for Delete, "escape" for Cancel.
fn answer_delete(workspace: &Entity<Workspace>, cx: &mut VisualTestContext, key: &str) {
    wait_for(cx, "the delete dialog", |cx| {
        delete_dialog(workspace, cx).is_some()
    });
    cx.simulate_keystrokes(key);
    cx.run_until_parked();
    assert!(delete_dialog(workspace, cx).is_none(), "still open");
}

fn has_branch(root: &Path, name: &str) -> bool {
    git::ref_exists(root, &format!("refs/heads/{name}"))
}

/// The box is unchecked, so Delete alone keeps the branch; checked, the
/// branch goes with the worktree, commits only it has included.
#[gpui::test]
async fn deleting_a_worktree_deletes_its_branch_only_if_asked(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "branch");
    run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "only here"]);
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the end of it", |cx| {
        !wt.exists() && workspace.read_with(cx, |w, _| w.removing.is_empty())
    });
    assert!(has_branch(&root, "branch"));

    // The same branch in a worktree again, and Space checks the box.
    run_git(
        &root,
        &["worktree", "add", "-q", wt.to_str().unwrap(), "branch"],
    );
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktree again", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 2)
    });
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    let boxed = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::DeleteWorktree {
                branch: Some(branch),
                delete_branch,
                ..
            }) => (branch.name.clone(), branch.only_here, *delete_branch),
            _ => panic!("no dialog, or no branch in it"),
        })
    };
    assert_eq!(boxed(&mut cx), ("branch".into(), Some(1), false));
    cx.simulate_keystrokes("space");
    assert!(boxed(&mut cx).2);
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the branch to go", |_| {
        !has_branch(&root, "branch")
    });
    assert!(!wt.exists());
    assert!(!cx.has_pending_prompt(), "it said what would be lost");
}

/// Projects are listed by GitHub owner, whatever order they were added in,
/// and stepping through worktrees follows the list. The next start knows the
/// owners before Git is asked.
#[gpui::test]
async fn projects_are_grouped_by_their_github_owner(cx: &mut TestAppContext) {
    let repos: Vec<_> = (0..4).map(|_| repo()).collect();
    let roots: Vec<PathBuf> = repos.iter().map(|(_, root)| root.clone()).collect();
    let config_path = repos[0].0.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    let load = |cx: &mut VisualTestContext| {
        workspace.update(cx, |w, cx| {
            for root in &roots {
                w.insert_project(root.clone(), cx);
            }
            w.refresh_all(cx);
        });
        wait_for(cx, "the projects", |cx| {
            workspace.read_with(cx, |w, _| {
                w.projects
                    .iter()
                    .all(|p| p.loaded && !p.worktrees.is_empty())
            })
        });
    };
    load(&mut cx);
    assert!(cx.debug_bounds("owner-Not on GitHub").is_none());

    for (ix, url) in [
        (1, "git@github.com:Acme/one.git"),
        (2, "https://github.com/me/two"),
        (3, "https://github.com/acme/three"),
    ] {
        run_git(&roots[ix], &["remote", "add", "origin", url]);
    }
    let groups = |w: &Workspace| -> Vec<(Option<String>, Vec<usize>)> {
        w.projects_by_owner()
            .into_iter()
            .map(|group| {
                let places = group.projects.iter().map(|(ix, _)| *ix).collect();
                (group.owner.map(String::from), places)
            })
            .collect()
    };
    let expected = vec![
        (Some("Acme".to_string()), vec![1, 3]),
        (Some("me".to_string()), vec![2]),
        (None, vec![0]),
    ];
    workspace.update(&mut cx, |w, cx| w.refresh_all(cx));
    wait_for(&mut cx, "the owners", |cx| {
        workspace.read_with(cx, |w, _| groups(w) == expected && w.config_save.is_idle())
    });
    workspace.read_with(&cx, |w, _| {
        assert_eq!(
            w.visible_worktrees(),
            [1, 3, 2, 0].map(|ix| roots[ix].clone())
        );
    });
    let mut top = |owner: &'static str| cx.debug_bounds(owner).expect(owner).top();
    let tops = [
        top("owner-Acme"),
        top("owner-me"),
        top("owner-Not on GitHub"),
    ];
    assert!(tops.is_sorted(), "{tops:?}");

    let saved = Config::load(&config_path).unwrap();
    let owners: Vec<_> = saved.projects.iter().map(|p| p.owner.as_deref()).collect();
    assert_eq!(owners, [None, Some("Acme"), Some("me"), Some("acme")]);
    let (window, mut second) = open(&mut cx, config_path);
    let again = window.root(&mut second).unwrap();
    again.read_with(&second, |w, _| assert_eq!(groups(w), expected));
}

/// Scrolled among a project's worktrees, its name and its owner's stay at the
/// top, until the next ones push them out. Folding a project from there
/// leaves it where it is.
#[gpui::test]
async fn owners_and_projects_stay_at_the_top_while_scrolling(cx: &mut TestAppContext) {
    let dir = tempfile::tempdir().unwrap();
    let mut kept = Vec::new();
    let mut roots = Vec::new();
    for (name, owner) in [("one", "acme"), ("two", "me")] {
        let (made, root) = repo();
        let named = dir.path().canonicalize().unwrap().join(name);
        fs::rename(&root, &named).unwrap();
        let origin = format!("https://github.com/{owner}/{name}");
        run_git(&named, &["remote", "add", "origin", &origin]);
        for n in 1..=8 {
            add_worktree(&named, &format!("{name}-{n}"));
        }
        kept.push(made);
        roots.push(named);
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    cx.simulate_resize(gpui::size(px(900.), px(300.)));
    workspace.update(&mut cx, |w, cx| {
        for root in &roots {
            w.insert_project(root.clone(), cx);
        }
    });
    wait_for(&mut cx, "the worktrees", |cx| {
        workspace.read_with(cx, |w, _| w.projects.iter().all(|p| p.worktrees.len() == 9))
            && cx.debug_bounds("owner-me").is_some()
    });
    let list = workspace.read_with(&cx, |w, _| w.sidebar_scroll.bounds());
    let scroll_to = |cx: &mut VisualTestContext, y: gpui::Pixels| {
        workspace.update(cx, |w, cx| {
            w.sidebar_scroll.set_offset(gpui::point(px(0.), y));
            cx.notify();
        });
        cx.run_until_parked();
    };
    assert!(cx.debug_bounds("stuck-owner-acme").is_none());
    assert!(cx.debug_bounds("stuck-project-one").is_none());
    let next_owner = cx.debug_bounds("owner-me").unwrap().top() - list.top();

    // The wheel, over where the headings then are.
    for _ in 0..2 {
        cx.simulate_event(gpui::ScrollEvent {
            position: list.origin + gpui::point(px(50.), px(20.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-60.))),
            ..Default::default()
        });
        cx.run_until_parked();
    }
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.sidebar_scroll.offset().y, px(-120.));
    });
    let owner = cx.debug_bounds("stuck-owner-acme").unwrap();
    let project = cx.debug_bounds("stuck-project-one").unwrap();
    assert_eq!(owner.top(), list.top());
    assert_eq!(owner.size.width, list.size.width);
    assert_eq!(project.top(), owner.bottom());

    // The next owner pushes both out, then takes their place.
    scroll_to(&mut cx, -(next_owner - px(15.)));
    let pushed = cx.debug_bounds("stuck-owner-acme").unwrap();
    assert!(pushed.top() < list.top(), "{pushed:?}");
    assert!(cx.debug_bounds("stuck-owner-me").is_none());
    scroll_to(&mut cx, -(next_owner + px(100.)));
    assert!(cx.debug_bounds("stuck-owner-acme").is_none());
    assert!(cx.debug_bounds("stuck-project-one").is_none());
    assert_eq!(cx.debug_bounds("stuck-owner-me").unwrap().top(), list.top());
    assert!(cx.debug_bounds("stuck-project-two").is_some());

    // A click on the stuck name folds the project, not the row beneath it,
    // and another in the same place opens it again.
    scroll_to(&mut cx, px(-200.));
    let at = cx.debug_bounds("stuck-project-one").unwrap().center();
    for open in [false, true] {
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
        workspace.read_with(&cx, |w, _| {
            let expanded: Vec<_> = w.projects.iter().map(|p| p.expanded).collect();
            assert_eq!(expanded, [open, true]);
            assert_eq!(w.selected, None);
        });
    }
}

/// Starring a worktree moves nothing in the list. The button in the heading
/// hides the others, and projects with none starred, and says when a hidden
/// one needs a look. A project folded in the full list is open there, and
/// folds separately. Stars and the button are kept for the next start.
#[gpui::test]
async fn starred_worktrees_can_be_listed_alone(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "feat");
    let config_path = dir.path().join("config.json");
    let saved = |cx: &mut VisualTestContext| {
        wait_for(cx, "the config to save", |cx| {
            workspace.read_with(cx, |w, _| w.config_save.is_idle())
        });
        Config::load(&config_path).unwrap()
    };
    let toggle_star = |cx: &mut VisualTestContext| {
        workspace.update(cx, |w, cx| w.toggle_star(&wt, cx));
        cx.run_until_parked();
    };
    let click_filter = |cx: &mut VisualTestContext| {
        let at = cx.debug_bounds("show-starred").unwrap().center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
    };

    let rows = ["worktree-main", "worktree-feat"];
    let before = rows.map(|row| cx.debug_bounds(row).unwrap());
    toggle_star(&mut cx);
    assert_eq!(rows.map(|row| cx.debug_bounds(row).unwrap()), before);
    assert_eq!(saved(&mut cx).projects[0].starred, [wt.clone()].into());

    // Another project, with none.
    let (_other_dir, other) = repo();
    let other_shown = |w: &Workspace| w.sidebar_roots().contains(&other);
    workspace.update(&mut cx, |w, cx| {
        w.set_expanded(&root, false, cx);
        w.insert_project(other.clone(), cx);
        assert!(other_shown(w));
    });
    wait_for(&mut cx, "the other project", |cx| {
        workspace.read_with(cx, |w, _| w.projects[1].loaded)
    });
    click_filter(&mut cx);
    assert!(cx.debug_bounds("worktree-main").is_none());
    workspace.read_with(&cx, |w, _| assert!(!other_shown(w)));
    for open in [false, true] {
        workspace.update(&mut cx, |w, cx| assert_eq!(w.toggle_open(&root, cx), open));
        cx.run_until_parked();
        assert_eq!(cx.debug_bounds("worktree-feat").is_some(), open);
    }
    workspace.read_with(&cx, |w, _| assert!(!w.projects[0].expanded));
    let at = cx.debug_bounds("worktree-feat").unwrap().center();
    cx.simulate_click(at, gpui::Modifiers::none());
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.selected.as_ref(), Some(&wt));
        assert_eq!(w.visible_worktrees(), std::slice::from_ref(&wt));
    });
    assert!(saved(&mut cx).layout.starred);

    let (window, mut second) = open(&mut cx, config_path.clone());
    let again = window.root(&mut second).unwrap();
    wait_for(&mut second, "the starred, after a restart", |cx| {
        cx.debug_bounds("worktree-feat").is_some()
    });
    assert!(second.debug_bounds("worktree-main").is_none());
    // It's done: it mustn't save over what the first does next.
    again.update(&mut second, |w, _| w.config_broken = true);

    // An agent needs you in the one that isn't listed.
    assert!(cx.debug_bounds("hidden-needs-look").is_none());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_terminal(&root, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&root].terminals().next().is_some())
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        let terminal = w.sessions[&root].terminals().next().unwrap();
        terminal
            .read(cx)
            .type_text(&agent_reporting("state=blocked:app=codex"));
    });
    wait_for(&mut cx, "the button's dot", |cx| {
        workspace.update(cx, |_, cx| cx.notify());
        cx.run_until_parked();
        cx.debug_bounds("hidden-needs-look").is_some()
    });

    // Unstarred from its menu, the last one leaves the list empty.
    workspace.update(&mut cx, |w, _| w.worktree_menu = Some(wt.clone()));
    toggle_star(&mut cx);
    assert!(cx.debug_bounds("worktree-feat").is_none());
    workspace.read_with(&cx, |w, _| assert_eq!(w.worktree_menu, None));
    // A project added is shown, though nothing in it is starred.
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    cx.run_until_parked();
    assert!(cx.debug_bounds("worktree-main").is_some());

    // Removed from a terminal, a worktree takes its star with it.
    toggle_star(&mut cx);
    assert_eq!(saved(&mut cx).projects[0].starred.len(), 1);
    run_git(&root, &["worktree", "remove", wt.to_str().unwrap()]);
    workspace.update(&mut cx, |w, cx| w.refresh_all(cx));
    wait_for(&mut cx, "its row to go", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 1)
    });
    assert!(saved(&mut cx).projects[0].starred.is_empty());
}

/// The full list and the starred one are each scrolled where they were left,
/// whether it's switched here or by another copy of Heatblast.
#[gpui::test]
async fn each_list_keeps_its_place_however_its_switched(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "feat");
    // Short enough for the full list to scroll.
    cx.simulate_resize(gpui::size(px(900.), px(120.)));
    workspace.update(&mut cx, |w, cx| {
        w.toggle_star(&wt, cx);
        w.sidebar_scroll.set_offset(gpui::point(px(0.), px(-20.)));
        cx.notify();
    });
    let at = |cx: &mut VisualTestContext| {
        wait_for(cx, "the config to save", |cx| {
            workspace.read_with(cx, |w, _| w.config_save.is_idle())
        });
        workspace.read_with(cx, |w, _| {
            (w.config.layout.starred, w.sidebar_scroll.offset().y)
        })
    };
    assert_eq!(at(&mut cx), (false, px(-20.)));

    for starred in [true, false] {
        let base = Config::load(&config_path).unwrap();
        let mut theirs = base.clone();
        theirs.layout.starred = starred;
        theirs.save_merged(&base, &config_path, None).unwrap();
        // Saving anything here takes it in.
        workspace.update(&mut cx, |w, cx| {
            w.starred_folded.insert(root.clone());
            w.save_config(cx)
        });
        let y = if starred { px(0.) } else { px(-20.) };
        assert_eq!(at(&mut cx), (starred, y), "switched by another copy");
        workspace.read_with(&cx, |w, _| assert!(w.starred_folded.is_empty()));
    }
    for starred in [true, false] {
        workspace.update(&mut cx, |w, cx| w.show_starred(starred, cx));
        let y = if starred { px(0.) } else { px(-20.) };
        assert_eq!(at(&mut cx), (starred, y), "switched here");
    }
}

/// The settings open over the window from their button or their shortcut.
/// A theme or font picked there is on at once, and still is after a restart.
#[gpui::test]
async fn a_theme_and_font_are_picked_and_kept(cx: &mut TestAppContext) {
    use theme::{MonoFont, Theme};
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    assert_eq!(theme::current(), Theme::HeatblastDark);
    assert_eq!(theme::mono_font(), "JetBrains Mono NL");
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };

    click(&mut cx, "app-settings");
    let button = cx.debug_bounds("app-settings").unwrap();
    let menu = cx.debug_bounds("app-settings-menu").unwrap();
    assert!(menu.bottom() <= button.top(), "the menu covers its button");
    let before = theme::text();
    click(&mut cx, "theme-Catppuccin Latte");
    assert_eq!(theme::current(), Theme::CatppuccinLatte);
    assert_ne!(theme::text(), before);
    // The editor's own theme goes with it.
    cx.update(|_, cx| {
        let editor = gpui_component::Theme::global(cx);
        assert!(!editor.mode.is_dark());
        assert_eq!(editor.foreground, theme::text());
    });
    // It stays open, to try another.
    let system = format!("font-{}", MonoFont::System.name());
    click(&mut cx, Box::leak(system.into_boxed_str()));
    assert_eq!(theme::mono_font(), MonoFont::System.family());

    // Esc closes it, and so do its shortcut and a click elsewhere.
    let is_open = |cx: &VisualTestContext| workspace.read_with(cx, |w, _| w.modal.is_some());
    cx.simulate_keystrokes("escape");
    assert!(!is_open(&cx));
    cx.dispatch_action(ShowSettings);
    assert!(is_open(&cx));
    cx.dispatch_action(ShowSettings);
    assert!(!is_open(&cx));
    click(&mut cx, "app-settings");
    assert!(is_open(&cx));
    click(&mut cx, "app-settings");
    assert!(!is_open(&cx));

    wait_for(&mut cx, "the config to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });
    theme::set(Theme::default(), MonoFont::default());
    let (_again, _cx) = open(&mut cx, config_path);
    assert_eq!(theme::current(), Theme::CatppuccinLatte);
    assert_eq!(theme::mono_font(), MonoFont::System.family());
}

/// A new version is a button by the settings', or a dot on the button that
/// shows the sidebar while it's hidden, and either way opens the updater only
/// when clicked. The settings say which version this is.
#[gpui::test]
async fn an_update_is_offered_and_opened_only_when_asked(cx: &mut TestAppContext) {
    use std::cell::Cell;
    use std::rc::Rc;
    let dir = tempfile::tempdir().unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    let shown = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.run_until_parked();
        cx.debug_bounds(selector).is_some()
    };
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };

    // Built from source: the version, and nothing to check with.
    click(&mut cx, "app-settings");
    assert!(shown(&mut cx, "version"));
    assert!(!shown(&mut cx, "check-for-updates"));
    cx.simulate_keystrokes("escape");

    let opened = Rc::new(Cell::new(0));
    let check = opened.clone();
    cx.update(|_, cx| {
        let check = move || {
            check.set(check.get() + 1);
            true
        };
        updates::install_with(Some(Rc::new(check)), cx);
    });
    assert!(!shown(&mut cx, "update"));
    cx.update(|_, cx| updates::offer(Some("9.9.9".into()), cx));
    assert!(shown(&mut cx, "update"));
    assert!(!shown(&mut cx, "hidden-update"));
    assert_eq!(opened.get(), 0, "it opened by itself");
    click(&mut cx, "update");
    assert_eq!(opened.get(), 1);

    cx.dispatch_action(ToggleLeftSidebar);
    assert!(!shown(&mut cx, "update"));
    assert!(shown(&mut cx, "hidden-update"));
    click(&mut cx, "toggle-left");
    assert!(shown(&mut cx, "update"));

    // Put off or skipped.
    cx.update(|_, cx| updates::offer(None, cx));
    assert!(!shown(&mut cx, "update"));

    // The settings make way for the updater's window.
    click(&mut cx, "app-settings");
    click(&mut cx, "check-for-updates");
    assert_eq!(opened.get(), 2);
    workspace.read_with(&cx, |w, _| assert!(w.modal.is_none()));
}

/// Asked for updates while the updater is already looking by itself, it
/// opens the updater's window once that's done, and only once, however many
/// times it was asked.
#[gpui::test]
fn a_check_for_updates_waits_for_one_under_way(cx: &mut TestAppContext) {
    use std::cell::Cell;
    use std::rc::Rc;
    let busy = Rc::new(Cell::new(true));
    let opened = Rc::new(Cell::new(0));
    let (is_busy, opens) = (busy.clone(), opened.clone());
    cx.update(|cx| {
        let check = move || {
            if !is_busy.get() {
                opens.set(opens.get() + 1);
            }
            !is_busy.get()
        };
        updates::install_with(Some(Rc::new(check)), cx);
        updates::check(cx);
    });
    let wait = |cx: &mut TestAppContext| {
        cx.executor().advance_clock(Duration::from_secs(5));
        cx.run_until_parked();
    };
    wait(cx);
    cx.update(updates::check);
    wait(cx);
    assert_eq!(opened.get(), 0);
    busy.set(false);
    wait(cx);
    assert_eq!(opened.get(), 1, "once, for both");
    wait(cx);
    assert_eq!(opened.get(), 1, "it opened again");
    cx.update(updates::check);
    wait(cx);
    assert_eq!(opened.get(), 2, "asked again later");
}

/// The settings work from the keyboard alone: their shortcut, the arrow
/// keys through both lists, Return or Space to pick, and Esc.
#[gpui::test]
async fn settings_are_picked_with_the_keyboard(cx: &mut TestAppContext) {
    use theme::{MonoFont, Theme};
    let dir = tempfile::tempdir().unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    cx.dispatch_action(ShowSettings);
    // From the theme that's on, and no further than the first or last.
    cx.simulate_keystrokes("up down down down");
    assert_eq!(
        theme::current(),
        Theme::HeatblastDark,
        "moving picks nothing"
    );
    cx.simulate_keystrokes("enter");
    assert_eq!(theme::current(), Theme::CatppuccinMocha);
    cx.simulate_keystrokes("down down down down down down space");
    assert_eq!(theme::mono_font(), MonoFont::System.family());
    cx.simulate_keystrokes("up enter");
    assert_eq!(theme::mono_font(), MonoFont::JetbrainsMono.family());
    assert_eq!(theme::current(), Theme::CatppuccinMocha);
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(&cx, |w, _| w.modal.is_none()));
    // It opens on the theme that's on now.
    cx.dispatch_action(ShowSettings);
    cx.simulate_keystrokes("down enter");
    assert_eq!(theme::current(), Theme::CatppuccinLatte);
}

/// A theme picked just before quitting is saved, even if another copy of
/// Heatblast is saving at that moment.
#[gpui::test]
async fn quitting_saves_a_theme_just_picked(cx: &mut TestAppContext) {
    use theme::Theme;
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    wait_for(&mut cx, "the config to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });

    let lock = fs::File::create(config_path.with_extension("json.lock")).unwrap();
    lock.lock().unwrap();
    let other = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(lock);
    });
    // In one update, so the save in the background hasn't begun.
    let quit = workspace.update_in(&mut cx, |w, window, cx| {
        w.pick_theme(Theme::CatppuccinMocha, cx);
        w.confirm_quit(window, cx)
    });
    assert!(quit);
    other.join().unwrap();
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.theme, Theme::CatppuccinMocha);
}

/// A save that finished in the background, but wasn't taken in yet, doesn't
/// win over what was picked after it, even if that's a change back. What
/// another copy saved is kept.
#[gpui::test]
async fn quitting_saves_a_theme_changed_back(cx: &mut TestAppContext) {
    use theme::{MonoFont, Theme};
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    wait_for(&mut cx, "the config to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });
    workspace.update(&mut cx, |w, cx| {
        let mut theirs = w.config.clone();
        theirs.font = MonoFont::System;
        theirs
            .save_merged(&w.config_base, &config_path, None)
            .unwrap();
        w.pick_theme(Theme::CatppuccinMocha, cx);
        let sent = w.config.clone();
        let merged = sent
            .save_merged(&w.config_base, &config_path, None)
            .unwrap();
        w.config_written.lock().unwrap().done = Some((sent, merged));
        w.pick_theme(Theme::HeatblastDark, cx);
        w.save_config_now().unwrap();
    });
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.theme, Theme::HeatblastDark);
    assert_eq!(saved.font, MonoFont::System);
}

/// A save that was queued before the quit's own, but starts after it, has
/// older settings and leaves the file alone.
#[gpui::test]
async fn a_queued_save_never_undoes_the_one_at_quit(cx: &mut TestAppContext) {
    use theme::Theme;
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    wait_for(&mut cx, "the config to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });
    let queued = workspace.update(&mut cx, |w, cx| {
        w.pick_theme(Theme::HeatblastLight, cx);
        let slot = w.config_written.clone();
        let turn = slot.lock().unwrap().turn;
        let (ours, base) = (w.config.clone(), w.config_base.clone());
        w.pick_theme(Theme::CatppuccinMocha, cx);
        w.save_config_now().unwrap();
        save_in_background(&slot, turn, ours, &base, &config_path).unwrap()
    });
    assert!(queued.is_none());
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.theme, Theme::CatppuccinMocha);
}

/// Quitting updates the ignore rules of a file just shared, but doesn't
/// wait for ever for another copy that has the repository's rules locked.
/// The settings are saved either way.
#[gpui::test]
async fn quitting_never_hangs_on_a_repositorys_rules(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "the project to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });
    let root = workspace.read_with(&cx, |w, _| w.projects[0].root.clone());
    let share = |w: &mut Workspace, path: &str, cx: &mut Context<Workspace>| {
        let project = w.config.project_mut(&root).unwrap();
        project.shared_files.push(SharedFile {
            path: path.into(),
            mode: Default::default(),
            extra: Default::default(),
        });
        w.save_config(cx);
        w.save_config_now()
    };
    let rules = || fs::read_to_string(root.join(".git/info/exclude")).unwrap();

    workspace.update(&mut cx, |w, cx| share(w, "one.txt", cx).unwrap());
    assert!(rules().contains("one.txt"));

    let lock = fs::File::create(root.join(".git/heatblast-exclude.lock")).unwrap();
    lock.lock().unwrap();
    let started = Instant::now();
    workspace.update(&mut cx, |w, cx| {
        w.quit_by = None;
        assert!(share(w, "two.txt", cx).is_err());
        // Quitting saves twice, and waits once.
        let _ = w.save_config_now();
    });
    assert!(started.elapsed() < QUIT_WAIT + Duration::from_secs(1));
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.project(&root).unwrap().shared_files.len(), 2);
    drop(lock);
}

/// The tabs move to the left sidebar and back with a button. There they're
/// a list, in room that's the same however many there are, and go across
/// the top while that sidebar is hidden.
#[gpui::test]
async fn tabs_move_to_the_sidebar_and_back(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let names: Vec<String> = (0..20).map(|n| format!("file-{n}.txt")).collect();
    for name in &names {
        fs::write(root.join(name), "text\n").unwrap();
    }
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let click = |cx: &mut VisualTestContext, selector: &'static str| {
        cx.run_until_parked();
        let bounds = cx.debug_bounds(selector).expect(selector);
        cx.simulate_click(bounds.center(), gpui::Modifiers::none());
        cx.run_until_parked();
    };
    let shown = |cx: &VisualTestContext| workspace.read_with(cx, |w, _| w.sessions[&main].active);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        for name in &names[..3] {
            w.open_file(&main, Path::new(name), window, cx);
        }
    });
    cx.run_until_parked();
    assert!(
        cx.debug_bounds("side-tabs").is_none(),
        "on top to begin with"
    );
    assert_eq!(
        cx.debug_bounds("tab-0").unwrap().top(),
        cx.debug_bounds("tab-1").unwrap().top()
    );

    click(&mut cx, "tabs-to-side");
    let room = cx.debug_bounds("side-tabs").unwrap();
    let rows = [
        cx.debug_bounds("tab-0").unwrap(),
        cx.debug_bounds("tab-1").unwrap(),
    ];
    assert!(rows[0].bottom() <= rows[1].top(), "one under the other");
    assert!(room.contains(&rows[0].center()) && room.contains(&rows[1].center()));
    assert!(room.bottom() <= cx.debug_bounds("app-settings").unwrap().top());
    assert!(cx.debug_bounds("tabs-to-side").is_none(), "none on top");
    click(&mut cx, "tab-0");
    assert_eq!(shown(&cx), 0);

    // Many more: the same room, scrolled to the one just opened. Each goes
    // after the one shown, so before the two there were already.
    workspace.update_in(&mut cx, |w, window, cx| {
        for name in &names[3..] {
            w.open_file(&main, Path::new(name), window, cx);
        }
    });
    cx.run_until_parked();
    assert_eq!(cx.debug_bounds("side-tabs").unwrap(), room);
    assert_eq!(shown(&cx), 17);
    let last = cx.debug_bounds("tab-17").unwrap();
    assert!(last.bottom() <= room.bottom(), "{last:?} in {room:?}");

    // With the sidebar hidden they're on top, with the same one in view.
    let toggle = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| w.toggle_sidebar(Edge::Left, window, cx));
        cx.run_until_parked();
    };
    toggle(&mut cx);
    assert!(cx.debug_bounds("side-tabs").is_none());
    let button = cx.debug_bounds("tabs-to-side").unwrap();
    let last = cx.debug_bounds("tab-17").unwrap();
    assert!(last.right() <= button.left(), "{last:?} before {button:?}");
    assert_eq!(last.center().y, button.center().y);
    // The button there brings the sidebar back.
    click(&mut cx, "tabs-to-side");
    assert_eq!(cx.debug_bounds("side-tabs").unwrap(), room);
    let last = cx.debug_bounds("tab-17").unwrap();
    assert!(last.bottom() <= room.bottom() && last.top() >= room.top());

    // It's remembered.
    wait_for(&mut cx, "the config to save", |cx| {
        workspace.read_with(cx, |w, _| w.config_save.is_idle())
    });
    assert!(Config::load(&config_path).unwrap().layout.side_tabs);
    click(&mut cx, "tabs-to-top");
    assert!(cx.debug_bounds("side-tabs").is_none());
    assert!(cx.debug_bounds("tabs-to-side").is_some());
}

/// From a review: the folder that tells two files with the same name apart
/// could squeeze out the name, and push the × out of the tab.
#[gpui::test]
async fn a_long_folder_hint_leaves_room_for_the_title_and_close_button(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let long = "a-component-with-quite-a-long-name.test.tsx";
    let folders = [
        "packages/authentication-components/session-refresh-handlers",
        "packages/authentication-components/password-reset-handlers",
    ];
    for folder in folders {
        fs::create_dir_all(root.join(folder)).unwrap();
        for name in ["index.ts", long] {
            fs::write(root.join(folder).join(name), "text\n").unwrap();
        }
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    let open_file = |cx: &mut VisualTestContext, file: String| {
        workspace.update_in(cx, |w, window, cx| {
            w.select(main.clone(), window, cx);
            w.open_file(&main, Path::new(&file), window, cx);
        });
        cx.run_until_parked();
    };
    // Alone, it needs no hint: this is all the room its title wants.
    open_file(&mut cx, format!("{}/index.ts", folders[0]));
    assert!(cx.debug_bounds("tab-hint-0").is_none());
    let whole = cx.debug_bounds("tab-title-0").unwrap().size.width;
    open_file(&mut cx, format!("{}/index.ts", folders[1]));
    for folder in folders {
        open_file(&mut cx, format!("{folder}/{long}"));
    }
    let check = |cx: &mut VisualTestContext, place: &str, least: f32| {
        cx.run_until_parked();
        for (tab, title, hint, close) in [
            ("tab-0", "tab-title-0", "tab-hint-0", "close-tab-0"),
            ("tab-1", "tab-title-1", "tab-hint-1", "close-tab-1"),
            ("tab-2", "tab-title-2", "tab-hint-2", "close-tab-2"),
            ("tab-3", "tab-title-3", "tab-hint-3", "close-tab-3"),
        ] {
            let [tab_at, title_at, hint_at, close_at] =
                [tab, title, hint, close].map(|s| cx.debug_bounds(s).expect(s));
            let at = format!("{tab} {place}: {title_at:?} {hint_at:?} {close_at:?}");
            assert!(title_at.right() <= hint_at.left(), "{at}");
            assert!(hint_at.right() <= close_at.left(), "{at}");
            assert!(close_at.right() <= tab_at.right(), "{at}");
            assert_eq!(close_at.size.width, px(18.), "{at}");
            assert!(hint_at.size.width >= px(least), "{at}");
            assert!(title_at.size.width >= whole - px(1.), "{at}");
        }
    };
    check(&mut cx, "on top", 36.);
    workspace.update(&mut cx, |w, cx| w.show_side_tabs(true, cx));
    check(&mut cx, "at the side", 35.);
    // And in the narrowest sidebar.
    workspace.update(&mut cx, |w, cx| {
        w.config.layout.left.width = Sidebar::MIN_WIDTH;
        cx.notify();
    });
    check(&mut cx, "at the side, narrow", 22.);
    assert_eq!(
        cx.debug_bounds("side-tabs").unwrap().size.width,
        px(Sidebar::MIN_WIDTH - 1.),
        "all but the sidebar's edge"
    );

    // The whole path shows on hover, over the title or the folder, and in
    // both places. One of a kind, whole, has nothing more to say.
    let tells = |cx: &mut VisualTestContext, over: &'static str| {
        let none = gpui::Modifiers::none();
        cx.simulate_mouse_move(gpui::point(px(700.), px(500.)), None, none);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        assert!(cx.debug_bounds("whole-text").is_none(), "away from {over}");
        let at = cx.debug_bounds(over).expect(over).center();
        cx.simulate_mouse_move(at, None, none);
        cx.executor().advance_clock(Duration::from_secs(2));
        cx.run_until_parked();
        cx.debug_bounds("whole-text").is_some()
    };
    assert!(tells(&mut cx, "tab-title-0"));
    assert!(tells(&mut cx, "tab-hint-0"));
    open_file(&mut cx, "README.md".into());
    let alone = "tab-title-4";
    assert!(!tells(&mut cx, alone));
    workspace.update(&mut cx, |w, cx| w.show_side_tabs(false, cx));
    cx.run_until_parked();
    assert!(tells(&mut cx, "tab-hint-3"));
    assert!(!tells(&mut cx, alone));
}

/// Cmd (Ctrl elsewhere) shows the link under the mouse even while the
/// keyboard is in the file tree, which is what hears the key.
#[gpui::test]
async fn a_terminals_link_shows_with_the_keyboard_elsewhere(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    cx.update(|window, _| window.activate_window());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        w.open_terminal(&main, window, cx);
    });
    wait_for(&mut cx, "a terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    terminal.read_with(&cx, |t, _| t.type_text("clear; echo local''host:3000\r"));
    wait_for(&mut cx, "the link", |cx| {
        terminal
            .read_with(cx, |t, _| t.screen_text())
            .contains("localhost:3000")
    });
    cx.dispatch_action(ShowFiles);
    cx.run_until_parked();
    let link = terminal.read_with(&cx, |t, _| t.place_of("localhost:3000"));
    cx.simulate_mouse_move(link, None, gpui::Modifiers::none());
    let held = cx.update(|window, cx| {
        assert!(!terminal.read(cx).focus_handle(cx).is_focused(window));
        gpui::Modifiers::secondary_key(cx)
    });
    let shown = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        terminal.read_with(cx, |t, _| t.shown_link())
    };
    cx.simulate_modifiers_change(held);
    assert_eq!(shown(&mut cx).as_deref(), Some("http://localhost:3000"));
    cx.simulate_modifiers_change(gpui::Modifiers::none());
    assert_eq!(shown(&mut cx), None);
}

/// In the sidebar as across the top, a tab is dragged to a new place and
/// closed with its × or a middle-click.
#[gpui::test]
async fn side_tabs_are_dragged_and_closed(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(root.join(name), "text\n").unwrap();
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        for name in ["a.txt", "b.txt", "c.txt"] {
            w.open_file(&main, Path::new(name), window, cx);
        }
        w.show_side_tabs(true, cx);
    });
    cx.run_until_parked();
    let names = |cx: &VisualTestContext| {
        workspace.read_with(cx, |w, cx| {
            let editors = w.sessions[&main].editors();
            editors
                .map(|e| e.read(cx).name().to_string())
                .collect::<Vec<_>>()
        })
    };
    let none = gpui::Modifiers::none();
    let (from, to) = (
        cx.debug_bounds("tab-0").unwrap().center(),
        cx.debug_bounds("tab-2").unwrap().center(),
    );
    cx.simulate_mouse_down(from, MouseButton::Left, none);
    cx.simulate_mouse_move(from + gpui::point(px(0.), px(8.)), MouseButton::Left, none);
    cx.simulate_mouse_move(to, MouseButton::Left, none);
    cx.simulate_mouse_up(to, MouseButton::Left, none);
    cx.run_until_parked();
    assert_eq!(names(&cx), ["b.txt", "c.txt", "a.txt"]);

    let middle = cx.debug_bounds("tab-1").unwrap().center();
    cx.simulate_mouse_down(middle, MouseButton::Middle, none);
    cx.simulate_mouse_up(middle, MouseButton::Middle, none);
    cx.run_until_parked();
    assert_eq!(names(&cx), ["b.txt", "a.txt"]);
    // Its × is at the end of the row.
    let row = cx.debug_bounds("tab-0").unwrap();
    let close = gpui::point(row.right() - px(13.), row.center().y);
    cx.simulate_mouse_move(close, None, none);
    cx.simulate_click(close, none);
    cx.run_until_parked();
    assert_eq!(names(&cx), ["a.txt"]);
}

/// A theme picked in another copy of Heatblast is put on here when its
/// config is taken in, without undoing the font picked here.
#[gpui::test]
async fn a_theme_picked_in_another_copy_shows_here(cx: &mut TestAppContext) {
    use theme::{MonoFont, Theme};
    let dir = tempfile::tempdir().unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    let base = Config::load(&config_path).unwrap();
    let mut theirs = base.clone();
    theirs.theme = Theme::HeatblastLight;
    theirs.save_merged(&base, &config_path, None).unwrap();
    workspace.update(&mut cx, |w, cx| w.pick_font(MonoFont::System, cx));
    wait_for(&mut cx, "their theme", |_| {
        theme::current() == Theme::HeatblastLight
    });
    assert_eq!(theme::mono_font(), MonoFont::System.family());
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.theme, Theme::HeatblastLight);
    assert_eq!(saved.font, MonoFont::System);
}

/// A worktree's star is in the config no longer than the worktree is in Git:
/// deleted in the app, or by hand while it was closed.
#[gpui::test]
async fn a_star_goes_with_its_worktree(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let config_path = dir.path().join("config.json");
    let on_disk = || {
        Config::load(&config_path).unwrap().projects[0]
            .starred
            .clone()
    };
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "feat");
    workspace.update(&mut cx, |w, cx| w.toggle_star(&wt, cx));
    wait_for(&mut cx, "the star", |_| on_disk().contains(&wt));
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the star to go", |_| on_disk().is_empty());
    assert!(!wt.exists());
    let text = fs::read_to_string(&config_path).unwrap();
    assert!(!text.contains(wt.to_str().unwrap()), "{text}");

    // Two starred, and one of them removed with the app closed.
    workspace.update(&mut cx, |w, _| w.config_broken = true);
    let mut config = Config::load(&config_path).unwrap();
    config.projects[0].starred = [root.clone(), wt.clone()].into();
    fs::write(&config_path, serde_json::to_string(&config).unwrap()).unwrap();
    let (_window, mut second) = open(&mut cx, config_path.clone());
    wait_for(&mut second, "only its star to go", |_| {
        on_disk() == [root.clone()].into()
    });
}

/// The name being typed in a worktree's row, and what's wrong with it.
fn rename_field(
    workspace: &Entity<Workspace>,
    cx: &mut VisualTestContext,
) -> Option<(String, Option<String>)> {
    cx.run_until_parked();
    workspace.read_with(cx, |w, cx| {
        let renaming = w.renaming.as_ref()?;
        let typed = renaming.input.read(cx).text().to_string();
        Some((typed, renaming.error.as_ref().map(|e| e.to_string())))
    })
}

/// Rename, in a worktree's menu, turns its name into a field where it was,
/// and Enter renames its branch. The folder and all that's kept by it stay.
#[gpui::test]
async fn a_worktree_is_renamed_in_its_row(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "feat");
    cx.update(|window, _| window.activate_window());
    let config_path = dir.path().join("config.json");
    run_git(&root, &["update-ref", "refs/remotes/origin/feat", "main"]);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.toggle_star(&wt, cx);
        w.save_base_branch(&root, Some("refs/heads/feat"), cx);
    });
    cx.run_until_parked();
    let branch = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| w.worktree(&wt).unwrap().entry.branch.clone())
    };

    let row = cx.debug_bounds("worktree-feat").unwrap();
    let none = gpui::Modifiers::none();
    cx.simulate_mouse_down(row.center(), MouseButton::Right, none);
    cx.simulate_mouse_up(row.center(), MouseButton::Right, none);
    cx.run_until_parked();
    // After Unstar.
    cx.simulate_keystrokes("down down enter");
    assert_eq!(
        rename_field(&workspace, &mut cx),
        Some(("feat".into(), None))
    );
    assert_eq!(cx.debug_bounds("worktree-feat").unwrap(), row);

    // Esc leaves it alone, and so does the name it has.
    cx.simulate_input("nothing");
    cx.simulate_keystrokes("escape");
    assert_eq!(rename_field(&workspace, &mut cx), None);
    let rename = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| w.start_rename(&wt, window, cx));
        cx.run_until_parked();
    };
    rename(&mut cx);
    cx.simulate_keystrokes("enter");
    assert_eq!(rename_field(&workspace, &mut cx), None);
    assert!(has_branch(&root, "feat"));

    // A name that won't do is said, and stays to fix it. It's all picked, so
    // typing replaces it.
    rename(&mut cx);
    cx.simulate_input("main");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the refusal", |cx| {
        rename_field(&workspace, cx).is_some_and(|(_, error)| error.is_some())
    });
    let (typed, error) = rename_field(&workspace, &mut cx).unwrap();
    assert_eq!(typed, "main");
    assert_eq!(error.as_deref(), Some("another branch has this name"));
    let one_line = cx.debug_bounds("rename-error").unwrap().size.height;
    // A longer reason is all there, on more lines.
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("a name that is much too long to be said on one line of its row");
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the longer refusal", |cx| {
        rename_field(&workspace, cx).is_some_and(|(_, error)| error.is_some())
    });
    cx.run_until_parked();
    assert!(cx.debug_bounds("rename-error").unwrap().size.height >= one_line * 2.);
    cx.simulate_keystrokes("cmd-a");
    cx.simulate_input("login");
    assert_eq!(
        rename_field(&workspace, &mut cx),
        Some(("login".into(), None))
    );
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "the new name", |cx| {
        branch(cx).as_deref() == Some("login")
    });
    assert_eq!(rename_field(&workspace, &mut cx), None);
    assert!(has_branch(&root, "login") && !has_branch(&root, "feat"));
    assert!(cx.debug_bounds("worktree-login").is_some());
    let text = workspace.read_with(&cx, |w, _| {
        assert_eq!(w.selected.as_ref(), Some(&wt));
        assert_eq!(w.worktree_title(&wt), "app / login");
        said(w).unwrap()
    });
    assert!(text.contains("origin still has feat"), "{text}");
    wait_for(&mut cx, "the config", |_| {
        let project = &Config::load(&config_path).unwrap().projects[0];
        project.base_branch.as_deref() == Some("refs/heads/login") && project.starred.contains(&wt)
    });

    // The main worktree's name isn't one to change.
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| w.start_rename(&main, window, cx));
    assert_eq!(rename_field(&workspace, &mut cx), None);
}

/// As in the file tree, a click elsewhere keeps the name typed. With no
/// field left to say it under, a notice says why it couldn't be used.
#[gpui::test]
async fn clicking_away_renames_a_worktree(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, _) = load_with_worktree(cx, &dir, &root, "feat");
    cx.update(|window, _| window.activate_window());
    let none = gpui::Modifiers::none();
    let type_and_leave = |name: &str, cx: &mut VisualTestContext| {
        // From the ⋮ at its row's end this time.
        cx.run_until_parked();
        let row = cx.debug_bounds("worktree-feat").unwrap();
        let options = gpui::point(row.right() - px(14.), row.center().y);
        cx.simulate_mouse_move(options, None, none);
        cx.simulate_click(options, none);
        cx.run_until_parked();
        cx.simulate_keystrokes("down down enter");
        assert_eq!(rename_field(&workspace, cx), Some(("feat".into(), None)));
        assert!(workspace.read_with(cx, |w, _| w.worktree_menu.is_none()));
        cx.simulate_input(name);
        // A click in the field is for its text.
        let field = cx.debug_bounds("worktree-feat").unwrap();
        cx.simulate_click(field.origin + gpui::point(px(30.), px(14.)), none);
        assert_eq!(rename_field(&workspace, cx), Some((name.into(), None)));
        let main = cx.debug_bounds("worktree-main").unwrap().center();
        cx.simulate_click(main, none);
    };
    type_and_leave("main", &mut cx);
    wait_for(&mut cx, "the notice", |cx| {
        workspace.read_with(cx, |w, _| said(w).is_some())
    });
    let text = workspace.read_with(&cx, |w, _| said(w).unwrap());
    assert_eq!(
        text,
        "Couldn't rename feat to main: another branch has this name"
    );
    assert_eq!(rename_field(&workspace, &mut cx), None);
    assert!(has_branch(&root, "feat"));

    type_and_leave("login", &mut cx);
    wait_for(&mut cx, "the new name", |_| has_branch(&root, "login"));
    wait_for(&mut cx, "its row", |cx| {
        cx.debug_bounds("worktree-login").is_some()
    });
    assert!(!has_branch(&root, "feat"));
}

/// A push sends the branch by the name it has as it starts, and has that
/// tracked, so neither starts while the other is under way.
#[gpui::test]
async fn a_worktree_isnt_pushed_while_its_renamed(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "feat");
    cx.update(|window, _| window.activate_window());
    let type_name = |cx: &mut VisualTestContext| {
        workspace.update_in(cx, |w, window, cx| w.start_rename(&wt, window, cx));
        cx.run_until_parked();
        cx.simulate_input("login");
    };
    type_name(&mut cx);
    workspace.update(&mut cx, |w, _| w.pushing.insert(wt.clone()));
    cx.simulate_keystrokes("enter");
    let (_, error) = rename_field(&workspace, &mut cx).unwrap();
    assert!(error.unwrap().contains("being pushed"));
    cx.simulate_keystrokes("escape");
    workspace.update(&mut cx, |w, _| w.pushing.remove(&wt));

    type_name(&mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.commit_rename(window, cx);
        // Too late to call off, so it doesn't let a push through.
        let input = w.renaming.as_ref().unwrap().input.clone();
        input.update(cx, |_, cx| cx.emit(TextInputEvent::Cancel));
    });
    workspace.update(&mut cx, |w, cx| {
        assert!(w.is_being_renamed(&wt));
        w.push(wt.clone(), cx);
        assert!(w.pushing.is_empty());
        assert!(said(w).unwrap().contains("is being renamed"));
    });
    wait_for(&mut cx, "the new name", |cx| {
        workspace.read_with(cx, |w, _| w.renaming.is_none())
    });
    assert!(has_branch(&root, "login") && !has_branch(&root, "feat"));
}

/// An owner's picture is downloaded once for all of their projects and kept
/// on disk; without one, nothing is said.
#[gpui::test]
async fn projects_of_one_owner_share_a_picture_downloaded_once(cx: &mut TestAppContext) {
    let ((dir, one), (_dir2, two), (_dir3, three)) = (repo(), repo(), repo());
    let set_origin = |root: &Path, url: &str| run_git(root, &["remote", "add", "origin", url]);
    set_origin(&one, "git@github.com:Acme/one.git");
    set_origin(&two, "https://github.com/acme/two");
    set_origin(&three, "https://github.com/missing/three");
    let folder = dir.path().join("avatars");
    let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
    let start = |w: &mut Workspace, cx: &mut Context<Workspace>| {
        w.avatars.folder = Some(folder.clone());
        let asked = asked.clone();
        w.avatars.download = Arc::new(move |owner| {
            asked.lock().unwrap().push(owner.to_string());
            anyhow::ensure!(owner == "acme", "no such owner");
            Ok(crate::avatars::tests::png(8))
        });
        for root in [&one, &two, &three] {
            w.insert_project(root.clone(), cx);
        }
    };
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| start(w, cx));
    wait_for(&mut cx, "the pictures", |cx| {
        workspace.read_with(cx, |w, _| w.avatars.pictures.contains_key("acme"))
            && asked.lock().unwrap().len() == 2
    });
    // Refreshing doesn't ask again, even for the one that failed.
    workspace.update(&mut cx, |w, cx| w.refresh_all(cx));
    for _ in 0..10 {
        cx.run_until_parked();
        std::thread::sleep(Duration::from_millis(20));
    }
    let mut all = asked.lock().unwrap().clone();
    all.sort();
    assert_eq!(all, ["acme", "missing"]);
    workspace.read_with(&cx, |w, _| {
        let owners: Vec<_> = w.projects.iter().map(Project::owner).collect();
        assert_eq!(owners, [Some("Acme"), Some("acme"), Some("missing")]);
        assert_eq!(w.avatars.pictures.len(), 1);
        assert_eq!(said(w), None);
    });

    // An hour on, or after a restart, the one on disk is used.
    asked.lock().unwrap().clear();
    workspace.update(&mut cx, |w, cx| {
        w.avatars.pictures.clear();
        w.avatars.looked.clear();
        // Moved to an owner without a picture, it's noticed.
        run_git(&two, &["remote", "set-url", "origin", "git@gitlab.com:a/b"]);
        w.refresh_all(cx);
    });
    wait_for(&mut cx, "the kept picture", |cx| {
        workspace.read_with(cx, |w, _| {
            w.avatars.pictures.contains_key("acme") && w.projects[1].owner().is_none()
        }) && !asked.lock().unwrap().is_empty()
    });
    assert_eq!(*asked.lock().unwrap(), ["missing"]);
}

/// The Clean Up dialog, opened from the project's settings: nothing is
/// picked to begin with, one click picks what loses nothing, a worktree
/// that's in use can't be picked, and only what's picked goes, worktrees'
/// branches only if asked.
#[gpui::test]
async fn cleaning_up_deletes_only_what_is_picked(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    for name in ["squashed", "done", "dirty"] {
        run_git(&root, &["switch", "-qc", name, "main"]);
        fs::write(root.join(name), "done\n").unwrap();
        run_git(&root, &["add", "."]);
        run_git(&root, &["commit", "-qm", name]);
        run_git(&root, &["switch", "-q", "main"]);
        run_git(&root, &["merge", "-q", "--squash", name]);
        run_git(&root, &["commit", "-qm", "squashed (#1)"]);
    }
    run_git(&root, &["switch", "-qc", "unmerged", "main"]);
    run_git(&root, &["commit", "-q", "--allow-empty", "-m", "wip"]);
    run_git(&root, &["switch", "-q", "main"]);
    let (workspace, mut cx, new) = load_with_worktree(cx, &dir, &root, "new");
    for name in ["done", "dirty"] {
        let path = dir.path().join(name);
        run_git(
            &root,
            &["worktree", "add", "-q", path.to_str().unwrap(), name],
        );
    }
    let done = git::listed_path(&root, &dir.path().join("done"));
    let dirty = git::listed_path(&root, &dir.path().join("dirty"));
    fs::write(dirty.join("dirty"), "more\n").unwrap();
    // What a build left doesn't make a worktree one to check first.
    let exclude = git::common_dir(&root).unwrap().join("info/exclude");
    fs::write(exclude, "target/\n.env.local\n").unwrap();
    fs::create_dir(done.join("target")).unwrap();
    fs::write(done.join("target/app"), "built").unwrap();
    fs::write(new.join(".env.local"), "SECRET=1\n").unwrap();
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktrees", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 4)
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_settings(root.clone(), window, cx)
    });
    cx.run_until_parked();
    // The base branch is picked from the project's branches, and is saved
    // at once.
    let at = cx.debug_bounds("base-branch").unwrap().center();
    let base = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let picked = w.config.project(&root).unwrap().base_branch.clone();
            (picked, w.projects[0].base().cloned())
        })
    };
    wait_for(&mut cx, "the branches to pick from", |cx| {
        workspace.read_with(cx, |w, cx| match &w.modal {
            Some(Modal::Settings { base, .. }) => {
                base.read(cx).selected_value().is_none() && w.projects[0].loaded
            }
            _ => false,
        })
    });
    cx.simulate_click(at, gpui::Modifiers::none());
    cx.run_until_parked();
    cx.simulate_input("squashed");
    cx.run_until_parked();
    cx.simulate_keystrokes("enter");
    // By its full name, which no tag or remote branch shares.
    let squashed = Some("refs/heads/squashed".to_string());
    wait_for(&mut cx, "the base branch", |cx| {
        base(cx) == (squashed.clone(), squashed.clone())
    });
    // One that's gone isn't in the dropdown, but can still be let go of.
    let gone = Some("release/1.0".to_string());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.config.project_mut(&root).unwrap().base_branch = gone.clone();
        w.open_settings(root.clone(), window, cx)
    });
    cx.run_until_parked();
    let at = cx.debug_bounds("detect-base").unwrap().center();
    cx.simulate_click(at, gpui::Modifiers::none());
    wait_for(&mut cx, "the detected branch", |cx| {
        base(cx) == (None, Some("main".into()))
    });
    let click = |cx: &mut VisualTestContext, what: &'static str| {
        let at = cx.debug_bounds(what).expect(what).center();
        cx.simulate_click(at, gpui::Modifiers::none());
        cx.run_until_parked();
    };
    click(&mut cx, "clean-up");
    // What the dialog lists and what's picked in it, once it's read.
    let shown = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) if !c.deleting => {
                let found = c.found.as_ref()?.as_ref().unwrap();
                let mut names: Vec<_> = found.iter().map(|b| (b.group(), b.name.clone())).collect();
                let mut picked: Vec<_> = c.picked().map(|item| item.name.clone()).collect();
                names.sort();
                picked.sort();
                Some((names, picked))
            }
            _ => None,
        })
    };
    let listed = |names: &[(Group, &str)]| -> Vec<(Group, String)> {
        names.iter().map(|(g, n)| (*g, n.to_string())).collect()
    };
    wait_for(&mut cx, "the list", |cx| shown(cx).is_some());
    let (names, picked) = shown(&mut cx).unwrap();
    assert_eq!(
        names,
        listed(&[
            (Group::Safe, "done"),
            (Group::Safe, "squashed"),
            (Group::Check, "new"),
            (Group::Check, "unmerged"),
            (Group::InUse, "dirty"),
        ])
    );
    assert!(picked.is_empty());
    assert!(cx.debug_bounds("delete-picked").is_none(), "none picked");
    workspace.read_with(&cx, |w, _| {
        let Some(Modal::CleanUp(c)) = &w.modal else {
            panic!("closed");
        };
        let only_here = |name: &str| {
            let found = c.found.as_ref().unwrap().as_ref().unwrap();
            let item = found.iter().find(|item| item.name == name).unwrap();
            item.folder.as_ref().unwrap().only_here.clone()
        };
        assert!(only_here("done").is_empty());
        assert_eq!(only_here("new"), [".env.local"]);
    });

    click(&mut cx, "clean-up-unmerged");
    assert_eq!(shown(&mut cx).unwrap().1, ["unmerged"]);
    click(&mut cx, "clean-up-unmerged");
    click(&mut cx, "clean-up-dirty");
    assert!(shown(&mut cx).unwrap().1.is_empty(), "it's in use");
    click(&mut cx, "pick-safe");
    assert_eq!(shown(&mut cx).unwrap().1, ["done", "squashed"]);

    let note = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) => c.note.clone().unwrap(),
            _ => panic!("closed"),
        })
    };
    click(&mut cx, "delete-picked");
    wait_for(&mut cx, "them to go", |cx| {
        shown(cx).is_some_and(|(names, _)| names.len() == 4)
    });
    let (text, is_error) = note(&mut cx);
    assert!(
        text.starts_with("Deleted 1 worktree and 1 branch"),
        "{text}"
    );
    assert!(!is_error);
    assert!(!done.exists() && !has_branch(&root, "squashed"));
    // The box wasn't checked, so the worktree's branch is left, and listed
    // by itself.
    assert!(has_branch(&root, "done"));
    let (names, picked) = shown(&mut cx).unwrap();
    assert!(picked.is_empty());
    assert_eq!(names[0], (Group::Safe, "done".to_string()));

    // With it, a worktree and its branch go together. One that changed
    // since it was listed is kept, branch and all, and it says so.
    click(&mut cx, "clean-up-new");
    click(&mut cx, "clean-up-with-branches");
    fs::write(new.join("just-written"), "x").unwrap();
    click(&mut cx, "delete-picked");
    wait_for(&mut cx, "the answer", |cx| {
        shown(cx).is_some_and(|(names, _)| names.contains(&(Group::InUse, "new".into())))
    });
    let (text, is_error) = note(&mut cx);
    assert_eq!(text, "Kept the worktree new: uncommitted changes.");
    assert!(is_error && new.exists() && has_branch(&root, "new"));

    fs::remove_file(new.join("just-written")).unwrap();
    cx.simulate_keystrokes("escape");
    assert!(workspace.read_with(&cx, |w, _| w.modal.is_none()));
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_clean_up(root.clone(), window, cx)
    });
    wait_for(&mut cx, "the list again", |cx| shown(cx).is_some());
    click(&mut cx, "clean-up-new");
    click(&mut cx, "clean-up-with-branches");
    click(&mut cx, "delete-picked");
    wait_for(&mut cx, "both to go", |cx| {
        shown(cx).is_some_and(|(names, _)| names.len() == 3)
    });
    assert!(!new.exists() && !has_branch(&root, "new"));
    assert!(dirty.exists() && has_branch(&root, "dirty") && has_branch(&root, "unmerged"));
}

/// Not knowing which files are only in a worktree isn't knowing there are
/// none, so it isn't offered as safe.
#[test]
fn a_worktree_that_couldnt_be_checked_isnt_cleaned_up() {
    assert_eq!(clean_up::in_use(&RemovalCheck::default()), None);
    let check = RemovalCheck {
        ignored_unknown: true,
        ..RemovalCheck::default()
    };
    let why = clean_up::in_use(&check);
    assert_eq!(why.as_deref(), Some("couldn't be checked"));
}

/// What changed while the Clean Up dialog was open isn't lost: a commit on
/// no branch, and what was typed after the first look. Two worktrees that are
/// called the same are picked one by one.
#[gpui::test]
async fn cleaning_up_keeps_what_changed_and_what_wasnt_picked(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, work) = load_with_worktree(cx, &dir, &root, "work");
    for name in ["one", "two"] {
        let path = dir.path().join(name);
        run_git(
            &root,
            &["worktree", "add", "-q", "--detach", path.to_str().unwrap()],
        );
    }
    let one = git::listed_path(&root, &dir.path().join("one"));
    let two = git::listed_path(&root, &dir.path().join("two"));
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktrees", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 4)
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_clean_up(root.clone(), window, cx)
    });
    let listed = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) if !c.deleting && c.found.is_some() => c.items().len(),
            _ => 0,
        })
    };
    wait_for(&mut cx, "the list", |cx| listed(cx) == 3);
    let delete = |cx: &mut VisualTestContext, path: &Path| {
        workspace.update_in(cx, |w, window, cx| {
            w.pick_item(&Key::Worktree(path.to_path_buf()), cx);
            let Some(Modal::CleanUp(c)) = &w.modal else {
                panic!("closed");
            };
            assert_eq!(c.picked().count(), 1);
            w.delete_picked(window, cx);
        });
        wait_for(cx, "the answer", |cx| {
            workspace.read_with(cx, |w, _| match &w.modal {
                Some(Modal::CleanUp(c)) => !c.deleting && c.note.is_some(),
                _ => false,
            })
        });
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) => c.note.clone().unwrap().0.to_string(),
            _ => panic!("closed"),
        })
    };

    // Typed in after the first look, while Git was still checking.
    fs::write(two.join("notes.txt"), "notes\n").unwrap();
    run_git(&two, &["add", "."]);
    run_git(&two, &["commit", "-qm", "notes"]);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(two.clone(), window, cx);
        w.open_file(&two, Path::new("notes.txt"), window, cx)
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&two].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    wait_for(&mut cx, "the file to load", |cx| {
        editor.read_with(cx, |e, _| e.state()).is_some()
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| state.update(cx, |s, cx| s.focus(window, cx)));
    cx.simulate_input("y");
    assert!(editor.read_with(&cx, |e, _| e.is_dirty()));
    let mut item = workspace.read_with(&cx, |w, _| match &w.modal {
        Some(Modal::CleanUp(c)) => {
            let is_two = |item: &&crate::cleanup::Item| item.key() == Key::Worktree(two.clone());
            c.items().iter().find(is_two).unwrap().clone()
        }
        _ => panic!("closed"),
    });
    item.commit = git::resolve(&two, "HEAD").unwrap();
    let (answer, mut answered) = oneshot::channel();
    let (task_root, task_path) = (root.clone(), two.clone());
    let staying = crate::cleanup::Staying::default();
    workspace.update_in(&mut cx, |_, window, cx| {
        cx.spawn_in(window, async move |this, cx| {
            let result =
                Workspace::remove_checked(&this, &task_root, &staying, &item, &task_path, cx).await;
            let _ = answer.send(result);
        })
        .detach();
    });
    let mut result = None;
    wait_for(&mut cx, "it to be refused", |_| {
        result = answered.try_recv().ok().flatten();
        result.is_some()
    });
    assert_eq!(result.unwrap(), Err("1 unsaved file".to_string()));
    assert!(two.exists() && editor.read_with(&cx, |e, _| e.is_dirty()));
    workspace.update(&mut cx, |w, _| w.sessions.remove(&two));
    run_git(&two, &["reset", "-q", "--hard", "HEAD~1"]);

    // Listed on its branch, then moved off it with a commit.
    run_git(&work, &["switch", "-q", "--detach"]);
    run_git(&work, &["commit", "-q", "--allow-empty", "-m", "loose"]);
    let note = delete(&mut cx, &work);
    assert!(note.contains("changed since it was listed"), "{note}");
    assert!(work.exists());

    let note = delete(&mut cx, &one);
    assert!(note.starts_with("Deleted 1 worktree"), "{note}");
    assert!(!one.exists() && two.exists(), "only the one picked");

    // Its folder deleted by hand, Git's record of it can still go.
    fs::remove_dir_all(&two).unwrap();
    let note = delete(&mut cx, &two);
    assert!(note.starts_with("Deleted 1 worktree"), "{note}");
}

/// Safe to delete when it was listed, as main had the work, and then main
/// was reset to before the merge: both the worktree with its branch and the
/// one on no branch stay.
#[gpui::test]
async fn cleaning_up_keeps_what_main_no_longer_has(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, work) = load_with_worktree(cx, &dir, &root, "work");
    let loose = dir.path().join("loose");
    run_git(
        &root,
        &["worktree", "add", "-q", "--detach", loose.to_str().unwrap()],
    );
    for (name, path) in [("work", &work), ("loose", &loose)] {
        fs::write(path.join(name), "done\n").unwrap();
        run_git(path, &["add", "."]);
        run_git(path, &["commit", "-qm", name]);
        let head = git::resolve(path, "HEAD").unwrap();
        run_git(&root, &["merge", "-q", "--squash", &head]);
        run_git(&root, &["commit", "-qm", "squashed"]);
    }
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktrees", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 3)
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.open_clean_up(root.clone(), window, cx)
    });
    wait_for(&mut cx, "the list", |cx| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) => c.found.is_some(),
            _ => false,
        })
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        w.pick_safe(cx);
        let Some(Modal::CleanUp(c)) = &mut w.modal else {
            panic!("closed");
        };
        assert_eq!(c.picked().count(), 2);
        c.with_branches = true;
        run_git(&root, &["reset", "-q", "--hard", "HEAD~2"]);
        w.delete_picked(window, cx);
    });
    let note = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| match &w.modal {
            Some(Modal::CleanUp(c)) if !c.deleting => c.note.clone(),
            _ => None,
        })
    };
    wait_for(&mut cx, "the answer", |cx| note(cx).is_some());
    let (text, is_error) = note(&mut cx).unwrap();
    assert!(is_error);
    assert_eq!(text.split("main no longer has its changes").count(), 3);
    assert!(work.exists() && loose.exists() && has_branch(&root, "work"));
}

/// After a squash merge the branch's commits are on no other branch, but
/// its work is on main, so the dialog says so and nothing more is asked.
#[gpui::test]
async fn a_squash_merged_branch_is_said_to_be_safe_to_delete(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "squashed");
    fs::write(wt.join("feature.txt"), "done\n").unwrap();
    run_git(&wt, &["add", "."]);
    run_git(&wt, &["commit", "-qm", "feature"]);
    run_git(&root, &["merge", "-q", "--squash", "squashed"]);
    run_git(&root, &["commit", "-qm", "feature (#1)"]);
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    workspace.read_with(&cx, |w, _| match &w.modal {
        Some(Modal::DeleteWorktree {
            branch: Some(branch),
            delete_branch,
            ..
        }) => {
            assert_eq!(branch.only_here, Some(1));
            assert_eq!(branch.in_base.as_deref(), Some("main"));
            assert_eq!(lost_commits(branch), None);
            assert!(!delete_branch, "still only if asked");
        }
        _ => panic!("no dialog, or no branch in it"),
    });
    cx.simulate_keystrokes("space");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the branch to go", |_| {
        !has_branch(&root, "squashed")
    });
    assert!(!cx.has_pending_prompt());
}

/// The dialog said nothing would be lost with the branch, then an agent
/// committed while it was up.
#[gpui::test]
async fn a_commit_made_while_asking_keeps_the_branch_until_agreed(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "busy");
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "just now"]);
    cx.simulate_keystrokes("space");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the question", |cx| cx.has_pending_prompt());
    let (_, detail) = cx.pending_prompt().unwrap();
    assert!(
        detail.contains("1 commit is on no other branch"),
        "{detail}"
    );
    assert!(!wt.exists());
    cx.simulate_prompt_answer("Cancel");
    wait_for(&mut cx, "the end of it", |cx| {
        workspace.read_with(cx, |w, _| w.removing.is_empty())
    });
    assert!(has_branch(&root, "busy"));
}

/// Agreeing to lose one commit isn't agreeing to lose the next, made while
/// the question was up.
#[gpui::test]
async fn a_branch_that_moves_during_the_question_is_kept(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "busy");
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "just now"]);
    cx.simulate_keystrokes("space");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the question", |cx| cx.has_pending_prompt());
    run_git(&root, &["switch", "-q", "busy"]);
    run_git(&root, &["commit", "-q", "--allow-empty", "-m", "and again"]);
    run_git(&root, &["switch", "-q", "main"]);
    cx.simulate_prompt_answer("Delete Branch");
    wait_for(&mut cx, "the next question", |cx| {
        cx.has_pending_prompt() || !has_branch(&root, "busy")
    });
    assert!(has_branch(&root, "busy"), "deleted without asking");
    let (_, detail) = cx.pending_prompt().unwrap();
    assert!(detail.contains("2 commits are"), "{detail}");
    cx.simulate_prompt_answer("Delete Branch");
    wait_for(&mut cx, "the branch to go", |_| !has_branch(&root, "busy"));
    assert!(!cx.has_pending_prompt(), "nothing more was made");
}

/// The dialog said main has the branch's changes, and main was then reset to
/// before the merge.
#[gpui::test]
async fn a_base_reset_during_the_question_is_asked_about(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "merged");
    run_git(&wt, &["commit", "-q", "--allow-empty", "-m", "work"]);
    run_git(&root, &["merge", "-q", "--no-ff", "merged"]);
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    run_git(&root, &["reset", "-q", "--hard", "HEAD~1"]);
    cx.simulate_keystrokes("space");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the question", |cx| {
        cx.has_pending_prompt() || !has_branch(&root, "merged")
    });
    assert!(has_branch(&root, "merged"), "deleted without asking");
    let (_, detail) = cx.pending_prompt().unwrap();
    assert!(detail.contains("1 commit is on no other"), "{detail}");
    cx.simulate_prompt_answer("Cancel");
    wait_for(&mut cx, "the end of it", |cx| {
        workspace.read_with(cx, |w, _| w.removing.is_empty())
    });
    assert!(has_branch(&root, "merged"));
}

/// The checks take a while, and a dialog opened meanwhile isn't replaced.
#[gpui::test]
async fn the_delete_dialog_waits_for_the_one_open(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "waits");
    workspace.update_in(&mut cx, |w, window, cx| {
        w.remove_worktree(wt.clone(), window, cx);
        w.open_new_worktree(root.clone(), window, cx);
    });
    // Long enough for the checks.
    std::thread::sleep(Duration::from_millis(500));
    cx.run_until_parked();
    assert!(workspace.read_with(&cx, |w, _| matches!(
        w.modal,
        Some(Modal::NewWorktree { .. })
    )));
    workspace.update_in(&mut cx, |w, window, cx| w.close_modal(window, cx));
    answer_delete(&workspace, &mut cx, "escape");
    assert!(wt.is_dir());
}

/// A header stays at the top while its file is read, is pushed out by what
/// follows, and is where its file starts otherwise.
#[test]
fn file_headers_stay_while_their_file_is_read() {
    let mut files: Vec<_> = ["a", "b", "c"].map(FileDiff::named).into();
    for file in &mut files {
        // One more row each: File, Note.
        file.binary = true;
    }
    // Rows: heading, a (1-2), heading, b (4-5), c (6-7).
    let built = build_rows(&files, Some(1));
    assert_eq!(built.file_rows, [1, 4, 6]);
    // The notes wrap to different heights, as long lines do.
    let heights = [20., 40., 60., 20., 40., 20., 40., 20.];
    let top_of = |row: usize| heights[..row].iter().sum::<f32>();
    let places = |scrolled: f32| {
        let first = (0..heights.len()).rfind(|&row| top_of(row) <= scrolled);
        header_places(
            &built.rows,
            &built.file_rows,
            first.unwrap(),
            px(120.),
            |row| Some(px(top_of(row) - scrolled)),
        )
        .into_iter()
        .map(|(f, y)| (f, y / px(1.)))
        .collect::<Vec<_>>()
    };
    assert_eq!(places(0.), [(0, 20.)]);
    // Scrolled past its first row, a's header stays at the top.
    assert_eq!(places(30.), [(0, 0.), (1, 110.)]);
    assert_eq!(places(70.), [(0, 0.), (1, 70.)]);
    // The heading at 120 pushes it out: it ends there, not below.
    assert_eq!(places(100.), [(0, -20.), (1, 40.), (2, 100.)]);
    // The last file has nothing after it to be pushed by.
    assert_eq!(places(245.), [(2, 0.)]);
    // Rows further down aren't measured yet: the header just stays.
    let unmeasured = header_places(&built.rows, &built.file_rows, 2, px(120.), |_| None);
    assert_eq!(unmeasured, [(0, px(0.))]);
    assert!(header_places(&[], &[], 0, px(120.), |_| None).is_empty());
}

/// Long lines in the diff wrap, so all of them can be read: scrolling
/// sideways stopped short of their end, or didn't move at all. A reload that
/// adds lines above keeps the line being read where it is.
#[gpui::test]
async fn long_diff_lines_wrap_and_a_reload_keeps_the_place(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "wraps");
    let lines = |from: usize| -> String {
        (from..200)
            .map(|i| match i % 2 {
                0 => format!("short {i}\n"),
                _ => format!("long {i} {}\n", "word ".repeat(70)),
            })
            .collect()
    };
    fs::write(wt.join("new.txt"), lines(100)).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_review(&wt, Review::Local, None, window, cx);
    });
    let has_lines = |cx: &mut VisualTestContext, n: usize| {
        workspace.read_with(cx, |w, _| {
            let rows = &w.sessions[&wt].local.rows;
            rows.iter().filter(|r| matches!(r, Row::Line(..))).count() == n
        })
    };
    wait_for(&mut cx, "the diff", |cx| has_lines(cx, 100));
    let row_of = |local: &DiffState, text: &str| {
        local.rows.iter().position(|row| match row {
            Row::Line(f, h, l) => local.files[*f].hunks[*h].lines[*l].text.starts_with(text),
            _ => false,
        })
    };
    workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&wt].local;
        let bounds = |text| {
            let row = row_of(local, text).unwrap();
            local.scroll.bounds_for_item(row).unwrap()
        };
        assert_eq!(bounds("short 100").size.height, DIFF_LINE_HEIGHT);
        let long = bounds("long 101");
        assert!(long.size.height >= DIFF_LINE_HEIGHT * 2., "{long:?}");
        assert_eq!(long.size.width, local.scroll.viewport_bounds().size.width);
    });

    // Reading line 151, a little into it.
    workspace.update(&mut cx, |w, cx| {
        let local = &w.sessions[&wt].local;
        local.scroll.scroll_to(gpui::ListOffset {
            item_ix: row_of(local, "long 151").unwrap(),
            offset_in_item: px(7.),
        });
        cx.notify();
    });
    cx.run_until_parked();
    let header = cx.debug_bounds("diff-header-new.txt").unwrap();
    fs::write(wt.join("new.txt"), lines(50)).unwrap();
    workspace.update(&mut cx, |w, cx| w.load_diff(&wt, cx));
    wait_for(&mut cx, "the reload", |cx| has_lines(cx, 150));
    workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&wt].local;
        // The same row of the file, as before: lines added in it move it on.
        let top = local.scroll.logical_scroll_top();
        assert_eq!(top.item_ix, row_of(local, "long 101").unwrap());
        assert_eq!(top.offset_in_item, px(7.));
        let list_top = local.scroll.viewport_bounds().top();
        assert_eq!(header.top(), list_top, "the header stays at the top");
    });

    // The row at the top gets shorter than it was scrolled into.
    workspace.update(&mut cx, |w, cx| {
        let local = &w.sessions[&wt].local;
        let mut top = local.scroll.logical_scroll_top();
        top.offset_in_item = px(35.);
        local.scroll.scroll_to(top);
        cx.notify();
    });
    cx.run_until_parked();
    let shorter = lines(50).replace(&"word ".repeat(70), "");
    fs::write(wt.join("new.txt"), shorter).unwrap();
    workspace.update(&mut cx, |w, cx| w.load_diff(&wt, cx));
    wait_for(&mut cx, "the shorter lines", |cx| {
        workspace.read_with(cx, |w, _| {
            let local = &w.sessions[&wt].local;
            local.load != Load::Never && !local.files[0].hunks[0].lines[1].text.contains("word")
        })
    });
    workspace.read_with(&cx, |w, _| {
        let local = &w.sessions[&wt].local;
        let row = row_of(local, "long 101").unwrap();
        let shown = local.scroll.bounds_for_item(row).unwrap();
        assert_eq!(shown.top(), local.scroll.viewport_bounds().top());
    });
}

/// Open File, on a file's header in the diff, opens it in a tab; a deleted
/// file has none. The one clicked in the panel is marked.
#[gpui::test]
async fn a_file_opens_from_its_header_in_the_diff(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "headers");
    fs::write(wt.join("new.txt"), "wide ".repeat(75) + "\n").unwrap();
    fs::remove_file(wt.join("README.md")).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_review(
            &wt,
            Review::Local,
            Some(("new.txt".into(), false)),
            window,
            cx,
        );
    });
    wait_for(&mut cx, "the header", |cx| {
        cx.debug_bounds("diff-header-new.txt").is_some()
    });
    assert!(cx.debug_bounds("diff-header-README.md").is_some());
    assert!(cx.debug_bounds("open-file-README.md").is_none(), "deleted");
    workspace.read_with(&cx, |w, _| {
        assert_eq!(
            w.sessions[&wt].local.picked_file,
            Some(("new.txt".into(), false))
        );
    });
    let button = cx.debug_bounds("open-file-new.txt").unwrap();
    let header = cx.debug_bounds("diff-header-new.txt").unwrap();
    assert_eq!(header.size.height, px(40.));
    assert!(header.right() >= button.right());

    cx.simulate_click(button.center(), gpui::Modifiers::none());
    cx.run_until_parked();
    workspace.read_with(&cx, |w, cx| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => assert_eq!(editor.read(cx).path(), wt.join("new.txt")),
        _ => panic!("no file opened"),
    });
}

/// From the review of 21 December: Delete stopped the worktree's
/// terminals, then Git refused a locked worktree, so agents were stopped
/// for nothing. Orca's worktrees really were locked.
#[gpui::test]
async fn deleting_a_locked_worktree_stops_nothing(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "locked");
    run_git(
        &root,
        &[
            "worktree",
            "lock",
            "--reason",
            "in use by Orca",
            wt.to_str().unwrap(),
        ],
    );
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_terminal(&wt, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the refusal", |cx| {
        workspace.read_with(cx, |w, _| w.notice.is_some())
    });
    assert!(!cx.has_pending_prompt(), "nothing to ask: Git won't do it");
    let notice = workspace.read_with(&cx, |w, _| w.notice.as_ref().unwrap().text.to_string());
    assert!(notice.contains("locked"), "{notice}");
    assert!(notice.contains("in use by Orca"), "{notice}");
    assert_eq!(selected_terminals(&workspace, &mut cx).len(), 1);
    assert!(wt.is_dir());
}

/// From the review of 21 December: with `status.showUntrackedFiles=no`,
/// an untracked file didn't count as a change, and `git worktree remove`
/// deleted it without asking.
#[gpui::test]
async fn deleting_asks_about_untracked_files_whatever_status_shows(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    run_git(&root, &["config", "status.showUntrackedFiles", "no"]);
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "untracked");
    fs::write(wt.join("draft.md"), "not committed\n").unwrap();
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the uncommitted-changes warning", |cx| {
        cx.has_pending_prompt()
    });
    let (title, _) = cx.pending_prompt().unwrap();
    assert!(title.contains("aren't committed"), "{title}");
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(wt.join("draft.md").is_file());
    assert_eq!(
        workspace.read_with(&cx, |w, _| w.projects[0].worktrees.len()),
        2
    );
}

/// Deleting names the ignored files only that worktree has, such as a
/// `.env.local` made there; a `.worktreeinclude` copy the main worktree
/// still has, and a shared file's link, aren't named.
#[cfg(unix)]
#[gpui::test]
async fn deleting_names_ignored_files_only_that_worktree_has(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    fs::write(root.join(".gitignore"), ".env\n.env.local\nlinked.txt\n").unwrap();
    run_git(&root, &["commit", "-qam", "ignore more"]);
    fs::write(root.join(".env"), "PORT=3000\n").unwrap();
    fs::write(root.join("linked.txt"), "shared\n").unwrap();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "ignored");
    fs::write(wt.join(".env"), "PORT=3000\n").unwrap();
    fs::write(wt.join(".env.local"), "SECRET=1\n").unwrap();
    std::os::unix::fs::symlink(root.join("linked.txt"), wt.join("linked.txt")).unwrap();
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    let detail = delete_dialog(&workspace, &mut cx).unwrap();
    let named = |file: &str| detail.lines().any(|line| line == file);
    assert!(named(".env.local"), "{detail}");
    assert!(!named("linked.txt") && !named(".env"), "{detail}");
    answer_delete(&workspace, &mut cx, "escape");
    cx.run_until_parked();
    assert!(wt.join(".env.local").is_file());
}

/// From the review of 21 December: removing a project closed only the
/// worktrees Git listed, so a terminal in one just made, which Git didn't
/// list yet, ran on where nothing could reach it.
#[gpui::test]
async fn removing_a_project_closes_worktrees_git_does_not_list_yet(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let made = dir.path().join("being-made");
    fs::create_dir(&made).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    // As create_worktree leaves it: open, and Git's list not read again yet.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.projects[0].repo_mut().unwrap().made.push(made.clone());
        w.select(made.clone(), window, cx);
        w.open_terminal(&made, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    workspace.update_in(&mut cx, |w, window, cx| w.remove_project(&root, window, cx));
    cx.run_until_parked();
    cx.simulate_prompt_answer("Remove");
    cx.run_until_parked();
    workspace.read_with(&cx, |w, _| {
        assert!(w.projects.is_empty());
        assert!(
            w.sessions.is_empty(),
            "{:?}",
            w.sessions.keys().collect::<Vec<_>>()
        );
        assert_eq!(w.selected, None);
    });
}

/// From the review of 21 December: Close Its Tabs on a worktree Git no
/// longer listed didn't look again after its prompt, so a worktree Git
/// listed again meanwhile lost its tabs and its row.
#[gpui::test]
async fn closing_a_gone_worktree_checks_again_after_asking(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "comes-back");
    fs::write(wt.join("notes.txt"), "one\n").unwrap();
    // A file with unsaved edits, so closing asks.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_file(&wt, Path::new("notes.txt"), window, cx)
    });
    let editor = workspace.read_with(&cx, |w, _| match w.sessions[&wt].active_item() {
        Some(Item::Editor(editor)) => editor.clone(),
        _ => panic!("the file should open in a tab"),
    });
    wait_for(&mut cx, "notes.txt to load", |cx| {
        editor.read_with(cx, |e, _| e.state()).is_some()
    });
    let state = editor.read_with(&cx, |e, _| e.state().unwrap());
    cx.update(|window, cx| state.update(cx, |s, cx| s.focus(window, cx)));
    cx.simulate_input("y");
    let gone = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| w.worktree(&wt).map(|w| w.gone))
    };

    // Moved away by an agent: its row stays, marked gone.
    let moved = dir.path().join("moved");
    run_git(
        &root,
        &[
            "worktree",
            "move",
            wt.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktree to go", |cx| gone(cx) == Some(true));
    cx.dispatch_action(CloseGoneWorktree { path: wt.clone() });
    cx.run_until_parked();
    assert!(cx.has_pending_prompt());

    // Moved back while the prompt is up: Close leaves it alone.
    run_git(
        &root,
        &[
            "worktree",
            "move",
            moved.to_str().unwrap(),
            wt.to_str().unwrap(),
        ],
    );
    workspace.update(&mut cx, |w, cx| w.refresh_project(&root, cx));
    wait_for(&mut cx, "the worktree to come back", |cx| {
        gone(cx) == Some(false)
    });
    cx.simulate_prompt_answer("Close");
    cx.run_until_parked();
    assert_eq!(gone(&mut cx), Some(false));
    assert_eq!(
        workspace.read_with(&cx, |w, _| w.sessions[&wt].items.len()),
        1
    );
}

/// From the review of 21 December: a tab's buttons held where the tab was
/// drawn, so a click landing after the tabs changed acted on whatever took
/// that place.
#[gpui::test]
async fn a_tab_click_acts_on_that_tab_even_after_the_tabs_change(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    for name in ["a.txt", "b.txt", "c.txt"] {
        fs::write(root.join(name), "x\n").unwrap();
    }
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    cx.update(|window, _| window.activate_window());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(root.clone(), cx));
    wait_for(&mut cx, "load", |cx| {
        workspace.read_with(cx, |w, _| w.projects[0].loaded)
    });
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(main.clone(), window, cx);
        for name in ["a.txt", "b.txt", "c.txt"] {
            w.open_file(&main, Path::new(name), window, cx);
        }
    });
    cx.run_until_parked();
    let shown = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match w.sessions[&main].active_item() {
            Some(Item::Editor(editor)) => editor.read(cx).name(),
            _ => String::new(),
        })
    };
    assert_eq!(shown(&mut cx), "c.txt");
    // b.txt's tab, as drawn; then a.txt closes, and the click lands before
    // the tabs are drawn again.
    let at = cx.debug_bounds("tab-1").expect("b.txt's tab").center();
    cx.update(|window, cx| {
        workspace.update(cx, |w, cx| w.remove_item_at(&main, 0, window, cx));
        for event in [
            gpui::PlatformInput::MouseDown(gpui::MouseDownEvent {
                position: at,
                modifiers: gpui::Modifiers::none(),
                button: gpui::MouseButton::Left,
                click_count: 1,
                first_mouse: false,
            }),
            gpui::PlatformInput::MouseUp(gpui::MouseUpEvent {
                position: at,
                modifiers: gpui::Modifiers::none(),
                button: gpui::MouseButton::Left,
                click_count: 1,
            }),
        ] {
            window.dispatch_event(event, cx);
        }
    });
    cx.run_until_parked();
    assert_eq!(shown(&mut cx), "b.txt");
}

/// From the review of 21 December: every worktree looked at kept its
/// diffs, up to 100,000 lines each, for good.
#[gpui::test]
async fn a_worktree_left_lets_go_of_its_diff_and_file_index(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "diffs");
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    fs::write(wt.join("README.md"), "hello\nchanged\n").unwrap();
    let loaded = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, _| {
            let diff = &w.sessions[&wt].diff;
            (diff.load != Load::Never).then(|| diff.files.len())
        })
    };
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
        w.read_file_list(&wt, cx);
    });
    let indexed = |cx: &VisualTestContext| {
        workspace.read_with(cx, |w, _| w.sessions[&wt].search_files.is_some())
    };
    wait_for(&mut cx, "the diff and index", |cx| {
        loaded(cx) == Some(1) && indexed(cx)
    });
    let (index, cache) = workspace.read_with(&cx, |w, _| {
        let session = &w.sessions[&wt];
        (
            Arc::downgrade(session.search_files.as_ref().unwrap()),
            Arc::downgrade(&session.diff.color_cache),
        )
    });
    workspace.update_in(&mut cx, |w, window, cx| {
        // Leave while fresh reads are still in flight.
        w.load_diff(&wt, cx);
        w.invalidate_file_list(&wt, cx);
        w.read_file_list(&wt, cx);
        w.select(main.clone(), window, cx);
    });
    wait_for(&mut cx, "the old reads to finish", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&wt].diff.reading.is_idle())
            && cache.upgrade().is_none()
    });
    assert!(index.upgrade().is_none() && !indexed(&cx));
    workspace.read_with(&cx, |w, _| {
        let diff = &w.sessions[&wt].diff;
        assert!(diff.load == Load::Never && diff.files.is_empty() && diff.rows.is_empty());
        assert!(w.sessions[&wt].scm.rows.is_empty());
    });
    // Shown again, it's read again.
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.read_file_list(&wt, cx);
    });
    wait_for(&mut cx, "the diff and index again", |cx| {
        loaded(cx) == Some(1) && indexed(cx)
    });
}

/// Agents work on while the delete prompt is up. What one wrote then was
/// deleted without a question, or found by Git only once the terminals had
/// been stopped, so Cancel didn't leave them running.
async fn a_file_written_while_the_delete_prompt_is_up(cx: &mut TestAppContext, untracked: &str) {
    let (dir, root) = repo();
    run_git(&root, &["config", "status.showUntrackedFiles", untracked]);
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "late");
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_terminal(&wt, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    fs::write(wt.join("draft.md"), "not committed\n").unwrap();
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the uncommitted-changes warning", |cx| {
        cx.has_pending_prompt()
    });
    let (title, _) = cx.pending_prompt().unwrap();
    assert!(title.contains("aren't committed"), "{title}");
    assert_eq!(selected_terminals(&workspace, &mut cx).len(), 1);
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert_eq!(selected_terminals(&workspace, &mut cx).len(), 1);
    assert!(wt.join("draft.md").is_file());

    // Agreed to, it goes, without being asked the same thing again.
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the warning", |cx| cx.has_pending_prompt());
    cx.simulate_prompt_answer("Delete Anyway");
    wait_for(&mut cx, "the folder to go", |_| !wt.exists());
    assert!(!cx.has_pending_prompt());
}

/// Submodules in the way of a delete, and work not committed: only the
/// first was named, and agreeing to it lost the other too.
#[test]
fn deleting_names_everything_it_would_lose() {
    let check = |uncommitted, submodules, unknown: Option<&str>| RemovalCheck {
        uncommitted,
        submodules,
        unknown: unknown.map(String::from),
        ..RemovalCheck::default()
    };
    let asked = |found: &RemovalCheck| found.needs_force("feat").unwrap();
    assert!(check(false, false, None).needs_force("feat").is_none());
    let (title, detail) = asked(&check(true, true, Some("fatal: no index")));
    assert_eq!(
        title,
        "feat has changes that aren't committed, and submodules"
    );
    for part in ["loses those changes", "aren't pushed", "fatal: no index"] {
        assert!(detail.contains(part), "{part}: {detail}");
    }
    // Agreeing to one isn't agreeing to another, whichever came first.
    let mut agreed = RemovalCheck::default();
    agreed.add(check(false, true, None));
    assert!(!check(false, true, None).beyond(&agreed));
    assert!(check(true, true, None).beyond(&agreed));
    assert!(check(false, true, Some("no index")).beyond(&agreed));
    agreed.add(check(true, false, None));
    assert!(!check(true, true, None).beyond(&agreed));
    // Commits on no branch are named too, and only those agreed to go.
    let loose = |head: &str| RemovalCheck {
        loose: Some(git::LooseCommits {
            head: head.into(),
            count: Some(2),
            holds: Vec::new(),
        }),
        ..check(false, false, None)
    };
    let (title, detail) = asked(&loose("a"));
    assert_eq!(title, "feat has commits that are on no branch");
    assert!(detail.starts_with("2 commits"), "{detail}");
    assert!(!loose("a").forces(), "Git doesn't mind them");
    let both = RemovalCheck {
        uncommitted: true,
        ..loose("a")
    };
    assert!(asked(&both).1.contains("2 commits"));
    assert!(loose("a").beyond(&agreed));
    agreed.add(loose("a"));
    assert!(!loose("a").beyond(&agreed));
    assert!(loose("b").beyond(&agreed));
    // Ones that something else keeps are nothing to lose.
    let mut kept = loose("c");
    kept.loose.as_mut().unwrap().count = Some(0);
    assert!(!kept.beyond(&agreed) && kept.needs_force("feat").is_none());
    // Something agreed to that has gone since asks nothing.
    assert!(!check(true, false, None).beyond(&agreed));
}

/// A detached worktree's commits go with it, and Git says nothing of it.
/// The dialog names them, even with the folder gone, and asks about ones made
/// while it's up.
#[gpui::test]
async fn deleting_names_commits_on_no_branch(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "loose");
    let commit = |name: &str| run_git(&wt, &["commit", "-q", "--allow-empty", "-m", name]);
    let ask = |cx: &mut VisualTestContext| {
        cx.dispatch_action(DeleteWorktree { path: wt.clone() });
        wait_for(cx, "the dialog", |cx| {
            delete_dialog(&workspace, cx).is_some()
        });
        delete_dialog(&workspace, cx).unwrap()
    };
    // On its branch when asked about, and moved off it meanwhile.
    let said = ask(&mut cx);
    assert!(!said.contains("on no branch"), "{said}");
    run_git(&wt, &["switch", "-q", "--detach"]);
    commit("one");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the question", |cx| {
        cx.has_pending_prompt() || !wt.exists()
    });
    assert!(wt.exists(), "deleted without asking");
    let (title, detail) = cx.pending_prompt().unwrap();
    assert!(title.contains("on no branch"), "{title}");
    assert!(detail.contains("1 commit here"), "{detail}");
    cx.simulate_prompt_answer("Cancel");
    wait_for(&mut cx, "the end of it", |cx| {
        workspace.read_with(cx, |w, _| w.removing.is_empty())
    });
    assert!(wt.exists());

    // Named from the start, so it's asked once.
    commit("two");
    fs::remove_dir_all(&wt).unwrap();
    let said = ask(&mut cx);
    assert!(said.contains("2 commits here are on no branch"), "{said}");
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the row to go, or a question", |cx| {
        cx.has_pending_prompt()
            || workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 1)
    });
    assert!(!cx.has_pending_prompt(), "{:?}", cx.pending_prompt());
}

/// Agreeing to lose the submodules made the delete forced, so a file an
/// agent wrote as it was stopped went without a word.
#[cfg(unix)]
#[gpui::test]
async fn whats_written_as_the_terminals_stop_is_asked_about(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "parting");
    fs::create_dir_all(root.join(".git/worktrees/parting/modules/lib")).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_terminal(&wt, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    let terminal = selected_terminals(&workspace, &mut cx).remove(0);
    terminal.update(&mut cx, |view, _| {
        view.type_text("trap 'sleep 0.3; echo work > parting.md; exit' HUP; echo rea''dy\r")
    });
    wait_for(&mut cx, "the trap", |cx| {
        terminal.read_with(cx, |view, _| view.screen_text().contains("ready"))
    });
    drop(terminal);
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the submodules warning", |cx| {
        cx.has_pending_prompt()
    });
    cx.simulate_prompt_answer("Delete Anyway");
    wait_for(&mut cx, "a question about the file", |cx| {
        cx.has_pending_prompt() || !wt.exists()
    });
    assert!(wt.join("parting.md").is_file(), "deleted without asking");
    let (title, _) = cx.pending_prompt().unwrap();
    assert_eq!(
        title,
        "parting has changes that aren't committed, and submodules"
    );
    cx.simulate_prompt_answer("Cancel");
    cx.run_until_parked();
    assert!(wt.join("parting.md").is_file());
    workspace.read_with(&cx, |w, _| {
        assert!(w.deleting.is_empty() && w.removing.is_empty());
    });
}

#[gpui::test]
async fn deleting_checks_again_after_the_prompt(cx: &mut TestAppContext) {
    a_file_written_while_the_delete_prompt_is_up(cx, "normal").await;
}

#[gpui::test]
async fn deleting_checks_again_with_untracked_files_hidden(cx: &mut TestAppContext) {
    a_file_written_while_the_delete_prompt_is_up(cx, "no").await;
}

/// Git refuses a worktree whose Git folder still holds a submodule's
/// repository, though none is checked out and nothing is uncommitted. That
/// was found only once the terminals had been stopped, and Delete Anyway
/// was never offered.
#[gpui::test]
async fn deleting_asks_about_what_a_submodule_left_before_stopping_anything(
    cx: &mut TestAppContext,
) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "submodule");
    fs::create_dir_all(root.join(".git/worktrees/submodule/modules/lib")).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_terminal(&wt, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the submodules warning", |cx| {
        cx.has_pending_prompt()
    });
    let (title, _) = cx.pending_prompt().unwrap();
    assert!(title.contains("has submodules"), "{title}");
    assert_eq!(selected_terminals(&workspace, &mut cx).len(), 1);
    cx.simulate_prompt_answer("Delete Anyway");
    wait_for(&mut cx, "the folder to go", |_| !wt.exists());
}

/// What Git says when it refuses is the last line of defence, so its words
/// are Git's own here, not ones made up.
#[test]
fn gits_refusals_are_told_apart() {
    let asked = |said: &str| {
        RemovalCheck::refused(&anyhow::anyhow!("git worktree remove failed: {said}"))
            .and_then(|check| check.needs_force("feat"))
            .map(|(title, _)| title)
    };
    assert_eq!(
        asked("fatal: working trees containing submodules cannot be moved or removed").as_deref(),
        Some("feat has submodules")
    );
    assert_eq!(
        asked("fatal: '/w' contains modified or untracked files, use --force to delete it")
            .as_deref(),
        Some("feat has changes that aren't committed")
    );
    // One `--force` doesn't get past a lock, so there's nothing to ask.
    let locked = "fatal: cannot remove a locked working tree, lock reason: usb disk\n\
                  use 'remove -f -f' to override or unlock first";
    assert_eq!(asked(locked), None);
}

/// With its folder already deleted by hand, every check failed, and that
/// was asked about as changes that might be lost.
#[gpui::test]
async fn deleting_a_worktree_whose_folder_is_gone_asks_once(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "vanished");
    fs::remove_dir_all(&wt).unwrap();
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the row to go, or a question", |cx| {
        cx.has_pending_prompt()
            || workspace.read_with(cx, |w, _| w.projects[0].worktrees.len() == 1)
    });
    assert!(!cx.has_pending_prompt(), "{:?}", cx.pending_prompt());
}

/// The checks before the prompt take a while in a big worktree, and
/// choosing Delete again meanwhile asked twice.
#[gpui::test]
async fn deleting_twice_asks_once_and_says_its_checking(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "twice");
    let removing = |cx: &VisualTestContext| {
        workspace.read_with(cx, |w, _| w.removing.iter().cloned().collect::<Vec<_>>())
    };
    workspace.update_in(&mut cx, |w, window, cx| {
        w.remove_worktree(wt.clone(), window, cx);
        w.remove_worktree(wt.clone(), window, cx);
    });
    assert_eq!(removing(&cx), std::slice::from_ref(&wt));
    wait_for(&mut cx, "the dialog", |cx| {
        delete_dialog(&workspace, cx).is_some()
    });
    // Long enough for a second one's checks to finish too.
    std::thread::sleep(Duration::from_millis(500));
    answer_delete(&workspace, &mut cx, "escape");
    cx.executor().advance_clock(Duration::from_secs(1));
    cx.run_until_parked();
    assert!(delete_dialog(&workspace, &mut cx).is_none(), "asked twice");
    assert!(removing(&cx).is_empty());

    // Called off, it can be chosen again.
    cx.dispatch_action(DeleteWorktree { path: wt.clone() });
    answer_delete(&workspace, &mut cx, "enter");
    wait_for(&mut cx, "the folder to go", |_| !wt.exists());
    wait_for(&mut cx, "the end of it", |cx| removing(cx).is_empty());
}

/// A diff let go of kept its count of staged files, so finding a file in
/// it after a read that failed sliced past the end and crashed.
#[gpui::test]
async fn a_diff_let_go_of_then_unreadable_doesnt_crash(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "reveal");
    let main = workspace.read_with(&cx, |w, _| w.projects[0].worktrees[0].entry.path.clone());
    fs::write(wt.join("README.md"), "changed\n").unwrap();
    run_git(&wt, &["add", "README.md"]);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.show_panel(Panel::Changes, window, cx);
    });
    wait_for(&mut cx, "the staged file", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&wt].local.staged == 1)
    });
    workspace.update_in(&mut cx, |w, window, cx| w.select(main, window, cx));
    // Git can't read it when it's shown again.
    fs::write(wt.join(".git"), "gitdir: /nowhere\n").unwrap();
    workspace.update_in(&mut cx, |w, window, cx| w.select(wt.clone(), window, cx));
    wait_for(&mut cx, "the failed read", |cx| {
        workspace.read_with(cx, |w, _| w.sessions[&wt].local.load.error().is_some())
    });
    workspace.update(&mut cx, |w, _| {
        let local = &mut w.sessions.get_mut(&wt).unwrap().local;
        assert_eq!((local.staged, local.files.len()), (0, 0));
        local.reveal = Some(("README.md".into(), false));
        w.reveal_in_diff(&wt, Review::Local);
    });
}

/// Find in a file marked every match alike, so which one it was on couldn't
/// be told.
#[gpui::test]
async fn find_in_a_file_marks_the_current_match(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "find");
    fs::write(wt.join("find.txt"), "one two\none\ntwo one\n").unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_file(&wt, Path::new("find.txt"), window, cx);
    });
    let state = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match w.sessions[&wt].active_item() {
            Some(Item::Editor(editor)) => editor.read(cx).state(),
            _ => None,
        })
    };
    wait_for(&mut cx, "the file", |cx| state(cx).is_some());
    let state = state(&mut cx).unwrap();
    let found = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        state.read_with(cx, |state, _| crate::editor::Found::of(state))
    };
    let matches_set = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match w.sessions[&wt].active_item() {
            Some(Item::Editor(editor)) => editor.read(cx).matches_set(),
            _ => panic!("no editor"),
        })
    };
    assert_eq!(found(&mut cx), Default::default());
    state.update(&mut cx, |s, cx| s.set_search_query("one", true, cx));
    let first = found(&mut cx);
    assert_eq!(*first.matches, [0..3, 8..11, 16..19]);
    assert_eq!(first.current, Some(0..3));
    assert_eq!(matches_set(&mut cx), 1);

    // Next marks only the current one again, not all there are.
    state.update(&mut cx, |s, cx| {
        s.next_search_match(cx);
        s.set_selections(vec![(17..18, false)], cx);
    });
    let second = found(&mut cx);
    assert_eq!(second.current, Some(8..11));
    assert_eq!(second.selected, vec![17..18; 1], "part of another match");
    assert_eq!(matches_set(&mut cx), 1);
    // The current match selected, as when Find opens on a word, is current.
    state.update(&mut cx, |s, cx| s.set_selections(vec![(8..11, false)], cx));
    assert!(found(&mut cx).selected.is_empty());
    state.update(&mut cx, |s, cx| s.close_search(cx));
    assert_eq!(found(&mut cx), Default::default());
    assert_eq!(matches_set(&mut cx), 2);
}

/// Next to a match on a line that wasn't on screen left the file scrolled
/// sideways as it was, with the match out of view.
#[gpui::test]
async fn find_scrolls_sideways_to_the_whole_match(cx: &mut TestAppContext) {
    let (dir, root) = repo();
    let (workspace, mut cx, wt) = load_with_worktree(cx, &dir, &root, "sideways");
    let gap = "filler\n".repeat(200);
    let far = "x ".repeat(300);
    // Near the start of a line; far along one; two far apart in one line.
    let text = format!(
        "needle\n{gap}{far}needle\n{gap}  needle\n{gap}needle {far}needle\n{gap}{far}only_one_of_these {far}\n"
    );
    fs::write(wt.join("find.txt"), text).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(wt.clone(), window, cx);
        w.open_file(&wt, Path::new("find.txt"), window, cx);
    });
    let state = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| match w.sessions[&wt].active_item() {
            Some(Item::Editor(editor)) => editor.read(cx).state(),
            _ => None,
        })
    };
    wait_for(&mut cx, "the file", |cx| state(cx).is_some());
    let state = state(&mut cx).unwrap();
    state.update_in(&mut cx, |s, window, cx| s.focus(window, cx));
    cx.run_until_parked();
    cx.dispatch_action(gpui_component::input::Search);
    cx.run_until_parked();
    cx.simulate_input("needle");
    cx.run_until_parked();
    let check = |cx: &mut VisualTestContext, ix: usize, what: &str| {
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            let matcher = &s.search_session().matcher;
            assert_eq!((matcher.current(), matcher.len()), (Some(ix), 5), "{what}");
            let found = s.range_to_bounds(&matcher.matched_ranges()[ix]).unwrap();
            let view = s.input_bounds();
            assert!(
                found.left() >= view.left() + s.line_number_width()
                    && found.right() <= view.right(),
                "{what}: {found:?} isn't in {view:?}"
            );
            -s.scroll_offset().x
        })
    };
    assert_eq!(check(&mut cx, 0, "first"), px(0.));
    for (ix, what) in [
        (1, "far right"),
        (2, "back left"),
        (3, "left"),
        (4, "same line"),
    ] {
        cx.simulate_keystrokes("enter");
        let scrolled = check(&mut cx, ix, what);
        assert_eq!(
            scrolled > px(0.),
            ix == 1 || ix == 4,
            "{what}: {scrolled:?}"
        );
    }
    for (ix, what) in [
        (3, "same line, back"),
        (2, "up"),
        (1, "far, up"),
        (0, "top"),
    ] {
        cx.simulate_keystrokes("shift-enter");
        check(&mut cx, ix, what);
    }
    // Scrolled away by hand, it stays there until Find moves again.
    state.update(&mut cx, |s, cx| {
        s.set_scroll_offset(gpui::point(px(-300.), px(0.)), cx)
    });
    cx.run_until_parked();
    let scrolled = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        state.read_with(cx, |s, _| -s.scroll_offset().x)
    };
    assert_eq!(scrolled(&mut cx), px(300.));
    // Nor does a click in its field move it, though Next's button does.
    let bar = state.read_with(&cx, |s, _| s.input_bounds());
    let in_bar = |x| gpui::point(x, bar.top() - px(20.));
    let field = in_bar(bar.left() + px(60.));
    let next = in_bar(bar.right() - px(148.));
    let none = gpui::Modifiers::none();
    cx.simulate_click(field, none);
    assert_eq!(scrolled(&mut cx), px(300.), "clicked the field");
    cx.simulate_click(next, none);
    assert!(check(&mut cx, 1, "clicked Next") > px(300.));

    // With one match, Next has nowhere else to go, but still shows it.
    state.update(&mut cx, |s, cx| {
        s.set_search_query("only_one_of_these", true, cx);
        s.set_scroll_offset(gpui::point(px(0.), px(0.)), cx);
    });
    cx.run_until_parked();
    cx.simulate_click(field, none);
    assert_eq!(scrolled(&mut cx), px(0.));
    cx.simulate_click(next, none);
    assert!(scrolled(&mut cx) > px(0.), "the only match");
    // Even with only its start cut off, where the library sees its end and
    // leaves it. Nothing else in the bar does.
    let cut_off = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        state.read_with(cx, |s, _| {
            let found = s.search_session().matcher.matched_ranges()[0].clone();
            let found = s.range_to_bounds(&found).unwrap();
            s.input_bounds().left() + s.line_number_width() - found.left()
        })
    };
    let away = scrolled(&mut cx) + cut_off(&mut cx).abs() + px(25.);
    state.update(&mut cx, |s, cx| {
        let y = s.scroll_y_f64();
        s.set_scroll_offset(gpui::point(-away, px(y as f32)), cx);
        s.set_scroll_y_f64(y, cx);
    });
    let was = cut_off(&mut cx);
    assert!((was - px(25.)).abs() < px(1.), "{was:?}");
    let replace = in_bar(bar.right() - px(204.));
    let replacing =
        |cx: &mut VisualTestContext| state.read_with(cx, |s, _| s.search_session().replace_mode);
    cx.simulate_click(field, none);
    assert_eq!(cut_off(&mut cx), was, "clicked the field");
    for on in [true, false] {
        cx.simulate_click(replace, none);
        assert_eq!(cut_off(&mut cx), was, "clicked Replace's toggle");
        assert_eq!(replacing(&mut cx), on);
    }
    cx.simulate_click(next, none);
    assert!(cut_off(&mut cx) <= px(0.), "clicked Next");
}

#[path = "split_tests.rs"]
mod side_by_side;

#[path = "folder_tests.rs"]
mod plain_folders;
