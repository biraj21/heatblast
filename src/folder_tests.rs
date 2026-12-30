//! Plain folders in the list, and adding one with the repositories in it.

use gpui::Modifiers;

use super::super::folders::AddFolder;
use super::*;
use crate::config::Panel;

/// A folder with `names` cloned in it, each from the owner given.
fn folder_of(names: &[(&str, Option<&str>)]) -> (tempfile::TempDir, PathBuf) {
    let (dir, source) = repo();
    let folder = dir.path().canonicalize().unwrap().join("work");
    for (name, owner) in names {
        let at = folder.join(name);
        fs::create_dir_all(at.parent().unwrap()).unwrap();
        run_git(
            dir.path(),
            &[
                "clone",
                "-q",
                source.to_str().unwrap(),
                at.to_str().unwrap(),
            ],
        );
        if let Some(owner) = owner {
            let url = format!("git@github.com:{owner}/app.git");
            run_git(&at, &["remote", "set-url", "origin", &url]);
        }
    }
    (dir, folder)
}

/// Picks `paths` with the + that adds projects.
fn pick(cx: &mut VisualTestContext, paths: &[&Path]) {
    cx.dispatch_action(AddProject);
    cx.run_until_parked();
    let paths = paths.iter().map(|path| path.to_path_buf()).collect();
    cx.simulate_path_prompt_response(|_| Some(paths));
}

fn adding(w: &Workspace) -> Option<&AddFolder> {
    match &w.modal {
        Some(Modal::AddFolder(adding)) => Some(adding),
        _ => None,
    }
}

/// Waits for the dialog to have looked, and gives the names it found.
fn found(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) -> Vec<String> {
    let names = |w: &Workspace| -> Option<Vec<String>> {
        let found = adding(w)?.found.as_ref()?.as_ref().unwrap();
        Some(found.iter().map(|repo| repo.name.clone()).collect())
    };
    wait_for(cx, "the dialog", |cx| {
        workspace.read_with(cx, |w, _| names(w).is_some())
    });
    cx.run_until_parked();
    workspace.read_with(cx, |w, _| names(w).unwrap())
}

fn click(cx: &mut VisualTestContext, selector: &'static str) {
    let at = cx.debug_bounds(selector).expect(selector).center();
    cx.simulate_click(at, Modifiers::none());
    cx.run_until_parked();
}

fn wait_for_projects(workspace: &Entity<Workspace>, cx: &mut VisualTestContext) {
    wait_for(cx, "the projects and the config", |cx| {
        workspace.read_with(cx, |w, _| {
            let loaded = |p: &Project| p.loaded && !p.worktrees.is_empty();
            w.projects.iter().all(loaded) && w.config_save.is_idle()
        })
    });
}

/// From the + to a terminal in the folder, with the repositories checked in
/// the dialog as projects beside it. It's listed first under the owner most
/// of them have, or whichever is picked, and is all still there after a
/// restart.
#[gpui::test]
async fn a_folder_is_added_with_its_repositories(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[
        ("api", Some("Acme")),
        ("old/web", Some("acme")),
        ("site", Some("me")),
        ("app", Some("Acme")),
    ]);
    let [api, web, site, app] = ["api", "old/web", "site", "app"].map(|name| folder.join(name));
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_project(app.clone(), cx));
    wait_for_projects(&workspace, &mut cx);

    pick(&mut cx, &[&folder]);
    assert_eq!(
        found(&workspace, &mut cx),
        ["api", "app", "old/web", "site"]
    );
    let to_add = |cx: &mut VisualTestContext| {
        workspace.read_with(cx, |w, cx| {
            let adding = adding(w).unwrap();
            let owner = adding.owner.read(cx).selected_value().cloned().flatten();
            (w.repos_to_add(adding), owner)
        })
    };
    let acme = Some("Acme".to_string());
    let all = vec![api.clone(), web.clone(), site.clone()];
    assert_eq!(to_add(&mut cx), (all.clone(), acme.clone()));
    // None, then all again. One that's a project already can't be changed.
    click(&mut cx, "check-repos");
    assert_eq!(to_add(&mut cx).0, <[PathBuf; 0]>::default());
    click(&mut cx, "check-repos");
    click(&mut cx, "found-app");
    assert_eq!(to_add(&mut cx).0, all);
    click(&mut cx, "found-site");
    assert_eq!(to_add(&mut cx).0, [api.clone(), web.clone()]);
    cx.simulate_keystrokes("enter");
    wait_for(&mut cx, "a terminal in the folder", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    wait_for_projects(&workspace, &mut cx);
    workspace.read_with(&cx, |w, _| {
        assert!(w.modal.is_none());
        assert_eq!(w.selected.as_ref(), Some(&folder));
        assert_eq!(said(w), None);
        let expected = [&folder, &app, &api, &web].map(PathBuf::clone);
        assert_eq!(w.sidebar_roots(), expected);
        assert_eq!(w.visible_worktrees(), expected);
        assert_eq!(w.worktree_title(&folder), "work");
    });
    let tops = ["owner-Acme", "folder-work", "worktree-main"]
        .map(|row| cx.debug_bounds(row).expect(row).top());
    assert!(tops.is_sorted(), "{tops:?}");

    // Under no owner, it's last.
    workspace.update(&mut cx, |w, cx| {
        w.toggle_star(&folder, cx);
        w.set_folder_owner(&folder, None, cx);
        // One that began before it was moved doesn't put it back.
        w.apply_project(&folder, super::super::folders::load(&folder), cx);
        assert_eq!(w.sidebar_roots().last(), Some(&folder));
    });
    wait_for_projects(&workspace, &mut cx);
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.folders.len(), 1);
    assert_eq!(saved.folders[0].owner, None);
    assert!(saved.folders[0].starred);
    assert_eq!(saved.projects.len(), 3);

    let (window, mut second) = open(&mut cx, config_path);
    let again = window.root(&mut second).unwrap();
    wait_for_projects(&again, &mut second);
    again.read_with(&second, |w, _| {
        assert_eq!(w.sidebar_roots().last(), Some(&folder));
        let project = w.project(&folder).unwrap();
        assert!(project.is_folder() && w.is_starred(project, &folder));
    });
    assert!(second.debug_bounds("folder-work").is_some());
}

/// One without repositories can be added too, and nothing is asked when
/// there's no owner to pick. A folder whose repository is broken says so.
/// Removing one leaves the projects in it.
#[gpui::test]
async fn a_folder_without_repositories_is_added_and_removed(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[("app", None)]);
    let notes = folder.join("notes");
    let broken = folder.join("broken");
    fs::create_dir_all(broken.join(".git")).unwrap();
    fs::create_dir_all(&notes).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();

    pick(&mut cx, &[&broken]);
    wait_for(&mut cx, "the error", |cx| {
        workspace.read_with(cx, |w, _| {
            said(w).is_some_and(|text| text.starts_with("Git can't read the repository in"))
        })
    });
    workspace.read_with(&cx, |w, _| assert!(w.modal.is_none()));

    // A repository is added at once, and the folders asked about in turn.
    pick(&mut cx, &[&notes, &folder.join("app"), &folder]);
    assert_eq!(found(&workspace, &mut cx), Vec::<String>::new());
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.projects.len(), 1);
        assert_eq!(adding(w).unwrap().folder, notes);
    });
    assert!(cx.debug_bounds("folder-owner").is_none());
    click(&mut cx, "add-folder-confirm");
    assert_eq!(found(&workspace, &mut cx), ["app"]);
    click(&mut cx, "add-folder-confirm");
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    wait_for_projects(&workspace, &mut cx);
    let app = folder.join("app");
    workspace.read_with(&cx, |w, _| {
        assert_eq!(
            w.sidebar_roots(),
            [notes.clone(), folder.clone(), app.clone()]
        );
        assert_eq!(w.selected.as_ref(), Some(&folder));
    });

    workspace.update_in(&mut cx, |w, window, cx| {
        w.remove_project(&folder, window, cx)
    });
    cx.run_until_parked();
    cx.simulate_prompt_answer("Remove");
    wait_for_projects(&workspace, &mut cx);
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.sidebar_roots(), [notes.clone(), app.clone()]);
        assert_eq!(w.selected, None);
        assert_eq!(w.config.folders.len(), 1);
    });
    assert!(app.is_dir());
}

/// In a folder the right sidebar has its files, kept current with what
/// changes in the repositories in it, and what needs Git says why it can't.
/// The panel shown before is back with the next worktree.
#[gpui::test]
async fn a_folder_shows_its_files_and_no_git(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[("app", None)]);
    let app = folder.join("app");
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.insert_project(app.clone(), cx);
        w.insert_folder(folder.clone(), None, cx);
        w.select(app.clone(), window, cx);
        w.show_panel(Panel::History, window, cx);
        w.select(folder.clone(), window, cx);
        assert_eq!(w.panel(), Panel::Files);
        assert_eq!(w.config.layout.panel, Panel::History);
    });
    wait_for_projects(&workspace, &mut cx);
    wait_for(&mut cx, "the folder's files", |cx| {
        cx.debug_bounds("tree-row-app").is_some()
    });

    cx.dispatch_action(ShowChanges);
    cx.dispatch_action(ShowHistory);
    cx.dispatch_action(NewWorktree);
    cx.dispatch_action(FindInFiles);
    cx.dispatch_action(GoToFile);
    cx.run_until_parked();
    workspace.read_with(&cx, |w, _| {
        assert_eq!(
            said(w).as_deref(),
            Some("work isn't a Git repository. Pick a worktree to find its files.")
        );
        assert!(w.modal.is_none());
        assert!(w.sessions[&folder].items.is_empty());
        assert_eq!(w.panel(), Panel::Files);
        assert_eq!(w.config.layout.panel, Panel::History);
    });

    // A repository in it is deleted, which only its own watch hears of.
    fs::remove_dir_all(&app).unwrap();
    workspace.update(&mut cx, |w, cx| {
        let changed = [(app.clone(), vec![PathBuf::from("a.txt")])].into();
        w.files_changed_in_folders(&changed, cx);
    });
    wait_for(&mut cx, "its row in the tree to go", |cx| {
        cx.debug_bounds("tree-row-app").is_none()
    });

    workspace.update_in(&mut cx, |w, window, cx| {
        w.select(app.clone(), window, cx);
        assert_eq!(w.panel(), Panel::History);
    });
}

/// Made a repository and added again, a folder is a project with the tabs
/// and star it had, here and in another copy of Heatblast.
#[gpui::test]
async fn a_folder_made_a_repository_keeps_its_tabs(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[("app", None)]);
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.insert_folder(folder.clone(), Some("acme".into()), cx);
        w.toggle_star(&folder, cx);
        w.select(folder.clone(), window, cx);
        w.open_terminal(&folder, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });
    wait_for_projects(&workspace, &mut cx);
    let (window, mut other_cx) = open(&mut cx, config_path);
    let other = window.root(&mut other_cx).unwrap();
    wait_for_projects(&other, &mut other_cx);

    run_git(&folder, &["init", "-q"]);
    run_git(&folder, &["commit", "-q", "--allow-empty", "-m", "one"]);
    pick(&mut cx, &[&folder]);
    let is_project = |w: &Workspace| {
        let project = w.project(&folder).unwrap();
        !project.is_folder() && project.loaded && w.is_starred(project, &folder)
    };
    wait_for(&mut cx, "the project", |cx| {
        workspace.read_with(cx, |w, _| is_project(w) && w.config_save.is_idle())
    });
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.projects.len(), 1);
        assert!(w.config.folders.is_empty());
        assert_eq!(w.sessions[&folder].terminals().count(), 1);
    });

    // The other takes it in with what it saves next.
    other.update(&mut other_cx, |w, cx| w.show_starred(true, cx));
    wait_for(&mut other_cx, "the project there", |cx| {
        other.read_with(cx, |w, _| {
            w.projects.len() == 1 && w.config.folders.is_empty() && is_project(w)
        })
    });
}

/// A read that began while it was a folder says nothing about the
/// repository it is now, whether it worked or not.
#[gpui::test]
async fn a_late_read_of_a_folder_leaves_the_repository_alone(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[]);
    fs::create_dir(&folder).unwrap();
    run_git(&folder, &["init", "-q"]);
    run_git(&folder, &["commit", "-q", "--allow-empty", "-m", "one"]);
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| {
        w.insert_project(folder.clone(), cx);
        for read in [&folder, &folder.join("gone")] {
            w.apply_project(&folder, super::super::folders::load(read), cx);
            let project = w.project(&folder).unwrap();
            assert_eq!(project.error, None);
            assert!(!project.loaded && project.worktrees.is_empty());
        }
    });
    wait_for_projects(&workspace, &mut cx);
}

/// A folder made a worktree of a repository elsewhere is only listed as
/// that, with its tabs and star, and has Git's panels, also in another copy
/// of Heatblast that has tabs in it. Once the worktree's gone, it can be
/// added as a folder again, though Git remembers the worktree.
#[gpui::test]
async fn a_folder_made_a_worktree_has_one_row(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[("app", None)]);
    let (app, feat) = (folder.join("app"), folder.join("feat"));
    fs::create_dir(&feat).unwrap();
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    workspace.update_in(&mut cx, |w, window, cx| {
        w.config.layout.panel = Panel::Changes;
        w.insert_folder(feat.clone(), None, cx);
        w.toggle_star(&feat, cx);
        w.select(feat.clone(), window, cx);
        w.open_terminal(&feat, window, cx);
    });
    wait_for(&mut cx, "the terminal", |cx| {
        !selected_terminals(&workspace, cx).is_empty()
    });

    wait_for_projects(&workspace, &mut cx);
    let (window, mut other_cx) = open(&mut cx, config_path.clone());
    let other = window.root(&mut other_cx).unwrap();
    other.update_in(&mut other_cx, |w, window, cx| {
        w.select(feat.clone(), window, cx);
        w.open_terminal(&feat, window, cx);
    });
    wait_for(&mut other_cx, "the terminal there", |cx| {
        !selected_terminals(&other, cx).is_empty()
    });
    let tabs = |w: &Workspace| w.sessions[&feat].terminals().count();
    let theirs = other.read_with(&other_cx, |w, _| tabs(w));

    let at = feat.to_str().unwrap();
    run_git(&app, &["worktree", "add", "-q", "-b", "feat", at]);
    pick(&mut cx, &[&feat]);
    wait_for(&mut cx, "the repository", |cx| {
        workspace.read_with(cx, |w, _| w.project(&app).is_some_and(|p| p.loaded))
    });
    wait_for_projects(&workspace, &mut cx);
    workspace.read_with(&cx, |w, _| {
        assert_eq!(w.sidebar_roots(), std::slice::from_ref(&app));
        assert_eq!(w.visible_worktrees(), [app.clone(), feat.clone()]);
        assert!(w.is_starred(w.project(&app).unwrap(), &feat));
        assert_eq!(w.sessions[&feat].terminals().count(), 1);
        assert_eq!(w.selected.as_ref(), Some(&feat));
        assert_eq!(w.panel(), Panel::Changes);
    });
    let saved = Config::load(&config_path).unwrap();
    assert!(saved.folders.is_empty());
    assert_eq!(saved.projects[0].starred, [feat.clone()].into());

    // The other takes it in with what it saves next, and they agree.
    for (copy, cx, open) in [(&other, &mut other_cx, theirs), (&workspace, &mut cx, 1)] {
        copy.update(cx, |w, cx| w.save_config(cx));
        wait_for(cx, "one row in each copy", |cx| {
            copy.read_with(cx, |w, _| {
                let idle = w.queue.is_idle() && w.config_save.is_idle();
                idle && w.projects.len() == 1 && w.projects[0].worktrees.len() == 2
            })
        });
        copy.read_with(cx, |w, _| {
            assert!(w.config.folders.is_empty());
            assert_eq!(tabs(w), open);
        });
    }
    assert!(Config::load(&config_path).unwrap().folders.is_empty());

    fs::remove_file(feat.join(".git")).unwrap();
    for locked in [false, true] {
        if locked {
            // Git then lists it as if it were still there.
            run_git(&app, &["worktree", "lock", at]);
        }
        let listed = crate::git::list_worktrees(&app).unwrap();
        assert!(listed[1].path == feat && listed[1].prunable != locked);
        workspace.update(&mut cx, |w, cx| {
            w.insert_folder(feat.clone(), None, cx);
            w.refresh_all(cx);
        });
        wait_for(&mut cx, "Git's list", |cx| {
            workspace.read_with(cx, |w, _| w.queue.is_idle() && w.config_save.is_idle())
        });
        workspace.read_with(&cx, |w, _| {
            assert_eq!(w.visible_worktrees(), [feat.clone(), app.clone()]);
            assert!(w.is_folder(&feat));
            assert_eq!(w.sessions[&feat].terminals().count(), 1);
        });
    }
}

/// Git goes on listing a worktree whose folder was deleted by hand once
/// another repository has one at that path. It's only listed as that one's,
/// with the tabs, whether or not it was a plain folder in between, and
/// whichever repository is read last.
#[gpui::test]
async fn a_path_another_repository_has_now_is_only_its(cx: &mut TestAppContext) {
    for was_folder in [true, false] {
        let (dir, folder) = folder_of(&[("app", None), ("lib", None)]);
        let [app, lib, feat] = ["app", "lib", "feat"].map(|name| folder.join(name));
        let at = feat.to_str().unwrap();
        run_git(&app, &["worktree", "add", "-q", "-b", "feat", at]);
        let (window, mut cx) = open(cx, dir.path().join("config.json"));
        let workspace = window.root(&mut cx).unwrap();
        workspace.update(&mut cx, |w, cx| w.insert_project(app.clone(), cx));
        wait_for_projects(&workspace, &mut cx);
        workspace.update_in(&mut cx, |w, window, cx| {
            w.select(feat.clone(), window, cx);
            w.open_terminal(&feat, window, cx);
        });
        wait_for(&mut cx, "the terminal", |cx| {
            !selected_terminals(&workspace, cx).is_empty()
        });

        let refresh = |cx: &mut VisualTestContext| {
            workspace.update(cx, |w, cx| w.refresh_all(cx));
            wait_for(cx, "Git's lists", |cx| {
                workspace.read_with(cx, |w, _| w.queue.is_idle() && w.config_save.is_idle())
            });
        };
        if was_folder {
            run_git(&app, &["worktree", "lock", at]);
        }
        fs::remove_dir_all(&feat).unwrap();
        if was_folder {
            fs::create_dir(&feat).unwrap();
            workspace.update(&mut cx, |w, cx| w.insert_folder(feat.clone(), None, cx));
            refresh(&mut cx);
        }
        run_git(&lib, &["worktree", "add", "-q", "-b", "other", at]);
        let listed = crate::git::list_worktrees(&app).unwrap();
        assert!(listed[1].path == feat && !listed[1].prunable);
        refresh(&mut cx);
        workspace.read_with(&cx, |w, _| {
            assert_eq!(w.is_folder(&feat), was_folder);
            assert!(!w.worktree(&feat).unwrap().is_live() || was_folder);
        });

        workspace.update(&mut cx, |w, cx| w.insert_project(lib.clone(), cx));
        wait_for_projects(&workspace, &mut cx);
        for _ in 0..2 {
            refresh(&mut cx);
            workspace.read_with(&cx, |w, _| {
                assert_eq!(
                    w.visible_worktrees(),
                    [app.clone(), lib.clone(), feat.clone()]
                );
                assert_eq!(w.project_of(&feat), Some(lib.as_path()));
                assert_eq!(w.worktree_label(&feat), "other");
                assert_eq!(w.sessions[&feat].terminals().count(), 1);
                assert!(w.config.folders.is_empty());
            });
        }
    }
}

/// However a dialog with nothing to add is closed, the folders picked with
/// it are still asked about. Cancelling one that has something stops there.
#[gpui::test]
async fn a_folder_with_nothing_to_add_leads_to_the_next(cx: &mut TestAppContext) {
    let (dir, folder) = folder_of(&[("app", None)]);
    let notes = folder.with_file_name("notes");
    fs::create_dir(&notes).unwrap();
    let (window, mut cx) = open(cx, dir.path().join("config.json"));
    let workspace = window.root(&mut cx).unwrap();
    workspace.update(&mut cx, |w, cx| w.insert_folder(notes.clone(), None, cx));
    let asked = |cx: &mut VisualTestContext| {
        found(&workspace, cx);
        workspace.read_with(cx, |w, _| adding(w).unwrap().folder.clone())
    };
    for way in ["escape", "enter", "button", "outside"] {
        pick(&mut cx, &[&notes, &folder]);
        assert_eq!(asked(&mut cx), notes);
        match way {
            "button" => click(&mut cx, "add-folder-cancel"),
            "outside" => {
                cx.simulate_click(gpui::point(px(5.), px(5.)), Modifiers::none());
                cx.run_until_parked();
            }
            key => cx.simulate_keystrokes(key),
        }
        let shown = workspace.read_with(&cx, |w, _| adding(w).is_some());
        assert!(shown, "{way} dropped the next one");
        assert_eq!(asked(&mut cx), folder, "{way}");
        cx.simulate_keystrokes("escape");
        workspace.read_with(&cx, |w, _| assert!(w.modal.is_none()));
    }

    pick(&mut cx, &[&folder, &notes]);
    assert_eq!(asked(&mut cx), folder);
    cx.simulate_keystrokes("escape");
    workspace.read_with(&cx, |w, _| {
        assert!(w.modal.is_none());
        assert!(w.projects.iter().all(|p| p.root == notes));
    });
}

/// The config is JSON, which can't hold a path that isn't UTF-8: one that
/// was in it would fail every save. Not every disk takes such names, so
/// these are made up.
#[cfg(unix)]
#[gpui::test]
async fn a_path_that_cannot_be_saved_is_not_added(cx: &mut TestAppContext) {
    use std::os::unix::ffi::OsStrExt;
    let (dir, folder) = folder_of(&[("app", None)]);
    let odd = folder.join(std::ffi::OsStr::from_bytes(b"odd-\xff"));
    let config_path = dir.path().join("config.json");
    let (window, mut cx) = open(cx, config_path.clone());
    let workspace = window.root(&mut cx).unwrap();
    let not_added = |cx: &mut VisualTestContext| {
        cx.run_until_parked();
        workspace.update(cx, |w, _| {
            let text = said(w).unwrap();
            assert!(text.ends_with("its path isn't valid UTF-8."), "{text}");
            assert!(w.projects.is_empty() && w.modal.is_none());
            w.notice = None;
        });
    };
    workspace.update(&mut cx, |w, cx| w.insert_project(odd.clone(), cx));
    not_added(&mut cx);
    workspace.update_in(&mut cx, |w, window, cx| {
        w.ask_about_folders(vec![odd.clone()], window, cx)
    });
    not_added(&mut cx);

    // Found in a folder, it's left out and the rest is added.
    pick(&mut cx, &[&folder]);
    found(&workspace, &mut cx);
    workspace.update(&mut cx, |w, _| {
        let Some(Modal::AddFolder(adding)) = &mut w.modal else {
            panic!("no dialog");
        };
        let Some(Ok(repos)) = &mut adding.found else {
            panic!("nothing found");
        };
        repos.push(crate::repo_scan::Found {
            root: odd.clone(),
            name: "odd".into(),
            owner: None,
        });
    });
    cx.simulate_keystrokes("enter");
    wait_for_projects(&workspace, &mut cx);
    workspace.read_with(&cx, |w, _| assert_eq!(said(w), None));
    let saved = Config::load(&config_path).unwrap();
    assert_eq!(saved.folders.len(), 1);
    assert_eq!(saved.projects.len(), 1);
}

/// Adding a folder, its row and its menu.
/// `cargo test folder_screenshots -- --ignored`.
#[test]
#[ignore = "writes screenshots"]
#[cfg(target_os = "macos")]
fn folder_screenshots() {
    use gpui::{AppContext as _, HeadlessAppContext, Pixels, PlatformInput, Point, point, size};

    let out = std::env::var_os("HEATBLAST_SCREENSHOTS")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("target/screenshots"));
    fs::create_dir_all(&out).unwrap();
    let (dir, folder) = folder_of(&[
        ("agents", Some("acme")),
        ("backend", Some("acme")),
        ("backup/backend-dec-7", Some("acme")),
        ("backup/backend-dec-9", Some("acme")),
        ("frontend", Some("acme")),
        ("scripts", None),
        ("website", Some("some-one")),
    ]);
    fs::write(folder.join("notes.md"), "# Notes\n").unwrap();
    let empty = folder.with_file_name("notes");
    fs::create_dir(&empty).unwrap();
    let mut cx = HeadlessAppContext::with_platform(
        Arc::new(gpui_platform_apple::AppleTextSystem::new()),
        Arc::new(crate::icons::Assets),
        gpui_platform::current_headless_renderer,
    );
    cx.allow_parking();
    cx.update(crate::init);
    // How far below the middle of each the dropdown is.
    for (name, width, height, below) in [("usual", 1280., 800., 174.), ("small", 720., 420., 100.)]
    {
        let config_path = dir.path().join(format!("config-{name}.json"));
        let window = cx
            .open_window(size(px(width), px(height)), move |window, cx| {
                cx.new(|cx| Workspace::new(config_path, window, cx))
            })
            .unwrap();
        cx.update_window(window.into(), |_, window, _| window.activate_window())
            .unwrap();
        // Time for Git and the shell, and for what fades in.
        let shoot = |cx: &mut HeadlessAppContext, step: &str| {
            let until = Instant::now() + Duration::from_millis(900);
            while Instant::now() < until {
                cx.run_until_parked();
                std::thread::sleep(Duration::from_millis(20));
                cx.advance_clock(Duration::from_millis(20));
            }
            cx.update_window(window.into(), |_, window, _| window.refresh())
                .unwrap();
            cx.run_until_parked();
            cx.capture_screenshot(window.into())
                .unwrap()
                .save(out.join(format!("folder-{step}-{name}.png")))
                .unwrap();
        };
        let change = |cx: &mut HeadlessAppContext,
                      act: &mut dyn FnMut(&mut Workspace, &mut Window, &mut Context<Workspace>)| {
            cx.update(|app| window.update(app, |w, window, cx| act(w, window, cx)).unwrap());
        };
        let press = |cx: &mut HeadlessAppContext, position: Point<Pixels>, button: MouseButton| {
            let down = gpui::MouseDownEvent {
                position,
                button,
                click_count: 1,
                ..Default::default()
            };
            let up = gpui::MouseUpEvent {
                position,
                button,
                click_count: 1,
                ..Default::default()
            };
            for event in [PlatformInput::MouseDown(down), PlatformInput::MouseUp(up)] {
                cx.update_window(window.into(), |_, window, cx| {
                    window.dispatch_event(event, cx);
                })
                .unwrap();
                cx.run_until_parked();
            }
        };
        change(&mut cx, &mut |w, window, cx| {
            w.avatars.folder = Some(dir.path().join("avatars"));
            w.avatars.download = Arc::new(|_| anyhow::bail!("no picture"));
            w.ask_about_folders(vec![empty.clone()], window, cx);
        });
        shoot(&mut cx, "empty");
        change(&mut cx, &mut |w, window, cx| {
            w.close_modal(window, cx);
            w.insert_project(folder.join("backend"), cx);
            w.insert_project(folder.join("website"), cx);
            w.ask_about_folders(vec![folder.clone()], window, cx);
        });
        shoot(&mut cx, "adding");
        change(&mut cx, &mut |w, _, cx| {
            if let Some(Modal::AddFolder(adding)) = &mut w.modal {
                adding.left_out.insert(folder.join("scripts"));
            }
            cx.notify();
        });
        let dropdown = point(px(width / 2. + 180.), px(height / 2. + below));
        press(&mut cx, dropdown, MouseButton::Left);
        shoot(&mut cx, "owner");
        change(&mut cx, &mut |w, window, cx| w.add_folder(window, cx));
        change(&mut cx, &mut |w, window, cx| {
            w.show_panel(Panel::Files, window, cx)
        });
        shoot(&mut cx, "added");
        // Its row beside one that's selected.
        change(&mut cx, &mut |w, window, cx| {
            w.select(folder.join("backend"), window, cx)
        });
        press(&mut cx, point(px(90.), px(104.)), MouseButton::Right);
        shoot(&mut cx, "menu");
        let hover = gpui::MouseMoveEvent {
            position: point(px(157.), px(186.)),
            ..Default::default()
        };
        cx.update_window(window.into(), |_, window, cx| {
            window.dispatch_event(PlatformInput::MouseMove(hover), cx);
        })
        .unwrap();
        shoot(&mut cx, "show-under");
    }
}
