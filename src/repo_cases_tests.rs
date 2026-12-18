//! Unusual repositories, made for real with Git: odd file names, renames,
//! mode changes, symlinks, submodules and a detached HEAD. Each checks that
//! changed files, the diff, ignore rules and the file tree agree with Git.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::diff::{self, FileStatus, Limits, LineKind};
use crate::file_tree;
use crate::git::tests::{git, repo};
use crate::git::{self};

fn collect(worktree: &Path) -> Vec<diff::FileDiff> {
    diff::collect(worktree, Some("main"), &HashSet::new(), Limits::DEFAULT)
        .unwrap()
        .files
}

#[cfg(unix)]
const UNTRACKED: &str = "new file\n2.txt";
#[cfg(windows)]
const UNTRACKED: &str = "new file 2.txt";

/// Names that trip up parsers. Windows doesn't allow control characters or
/// quotes in names.
#[cfg(windows)]
fn odd_names(_repo: &Path) -> Vec<PathBuf> {
    vec!["with space.txt".into(), "日本.txt".into()]
}

#[cfg(unix)]
fn odd_names(repo: &Path) -> Vec<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut names: Vec<PathBuf> = [
        "with space.txt",
        "日本.txt",
        "new\nline.txt",
        "tab\there \"q\".txt",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();
    // Not every file system takes names that aren't UTF-8; macOS doesn't.
    let odd = PathBuf::from(std::ffi::OsStr::from_bytes(b"odd\xff.txt"));
    if fs::write(repo.join(&odd), "a\n").is_ok() {
        names.push(odd);
    }
    names
}

#[test]
fn file_names_with_spaces_newlines_and_odd_bytes() {
    let (_dir, repo) = repo();
    let names = odd_names(&repo);
    for name in &names {
        fs::write(repo.join(name), "a\n").unwrap();
    }
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "odd names"]);
    for name in &names {
        fs::write(repo.join(name), "a\nb\n").unwrap();
    }
    fs::write(repo.join(UNTRACKED), "x\n").unwrap();

    let changed = git::changed_files(&repo, Some("main")).unwrap();
    let mut expected: Vec<PathBuf> = names.clone();
    expected.push(UNTRACKED.into());
    expected.sort();
    assert_eq!(changed.keys().cloned().collect::<Vec<_>>(), expected);
    assert_eq!(changed[Path::new(UNTRACKED)], FileStatus::Untracked);

    // The diff names them as they are, and has their lines.
    let files = collect(&repo);
    let paths: HashSet<String> = files.iter().map(|f| f.label()).collect();
    for name in &expected {
        assert!(
            paths.contains(&*name.to_string_lossy()),
            "{name:?} in {paths:?}"
        );
    }
    for file in &files {
        let added: Vec<_> = file
            .hunks
            .iter()
            .flat_map(|h| &h.lines)
            .filter(|l| l.kind == LineKind::Added)
            .collect();
        assert_eq!(added.len(), 1, "{}", file.label());
    }

    // Git can be asked about them, and the tree lists them.
    assert!(git::ignored(&repo, &expected).unwrap().is_empty());
    let entries = file_tree::read_entries(&repo, Path::new(""), false).unwrap();
    for name in &expected {
        assert!(entries.iter().any(|e| &e.path == name), "{name:?}");
    }
}

#[test]
fn renames_mode_changes_deletions_and_symlinks() {
    let (_dir, repo) = repo();
    fs::write(repo.join("old.txt"), "one\ntwo\nthree\n").unwrap();
    fs::write(repo.join("run.sh"), "echo hi\n").unwrap();
    fs::write(repo.join("gone.txt"), "bye\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("README.md", repo.join("link")).unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "files"]);

    git(&repo, &["mv", "old.txt", "renamed.txt"]);
    fs::remove_file(repo.join("gone.txt")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_file(repo.join("link")).unwrap();
        std::os::unix::fs::symlink(".gitignore", repo.join("link")).unwrap();
        std::os::unix::fs::symlink("/nowhere", repo.join("dangling")).unwrap();
    }

    let changed = git::changed_files(&repo, Some("main")).unwrap();
    assert_eq!(changed[Path::new("renamed.txt")], FileStatus::Renamed);
    assert!(!changed.contains_key(Path::new("old.txt")));
    assert_eq!(changed[Path::new("gone.txt")], FileStatus::Deleted);

    let files = collect(&repo);
    let file = |path: &str| files.iter().find(|f| f.path == Path::new(path)).unwrap();
    let renamed = file("renamed.txt");
    assert_eq!(renamed.status, FileStatus::Renamed);
    assert_eq!(renamed.old_path.as_deref(), Some(Path::new("old.txt")));
    assert!(renamed.hunks.is_empty());
    let gone = file("gone.txt");
    assert_eq!((gone.status, gone.deletions), (FileStatus::Deleted, 1));

    #[cfg(unix)]
    {
        assert_eq!(changed[Path::new("run.sh")], FileStatus::Modified);
        // Only the mode changed: listed, with no lines.
        assert!(file("run.sh").hunks.is_empty());
        // A link's change is its target, and a new link isn't followed.
        let link = file("link");
        let lines: Vec<_> = link.hunks[0]
            .lines
            .iter()
            .map(|l| (l.kind, l.text.as_str()))
            .collect();
        assert!(lines.contains(&(LineKind::Removed, "README.md")));
        assert!(lines.contains(&(LineKind::Added, ".gitignore")));
        let dangling = file("dangling");
        assert_eq!(dangling.status, FileStatus::Untracked);
        assert!(dangling.hunks.is_empty() && !dangling.binary);

        let entries = file_tree::read_entries(&repo, Path::new(""), false).unwrap();
        let kind = |name: &str| entries.iter().find(|e| e.name == name).unwrap().kind;
        assert_eq!(kind("link"), file_tree::Kind::Link { to_dir: false });
        assert_eq!(kind("dangling"), file_tree::Kind::Link { to_dir: false });
    }
}

#[test]
fn submodules_show_as_one_change() {
    let (_dir, repo) = repo();
    let (_sub_dir, sub) = crate::git::tests::repo();
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            sub.to_str().unwrap(),
            "lib",
        ],
    );
    git(&repo, &["commit", "-qm", "submodule"]);
    let inside = repo.join("lib");
    fs::write(inside.join("x.txt"), "x\n").unwrap();
    git(&inside, &["add", "."]);
    git(&inside, &["commit", "-qm", "moved on"]);
    // Untracked files inside belong to the submodule, not to us.
    fs::write(inside.join("scratch.txt"), "x\n").unwrap();

    let changed = git::changed_files(&repo, Some("main")).unwrap();
    assert_eq!(changed.keys().collect::<Vec<_>>(), [Path::new("lib")]);
    let files = collect(&repo);
    assert_eq!(files.len(), 1);
    assert!(
        files[0].hunks[0]
            .lines
            .iter()
            .any(|l| l.text.starts_with("Subproject commit"))
    );

    let entries = file_tree::read_entries(&repo, Path::new("lib"), false).unwrap();
    assert!(entries.iter().all(|e| e.name != ".git"));
}

#[test]
fn a_detached_head_is_named_by_its_commit() {
    let (_dir, repo) = repo();
    let path = git::tests::worktree_path(&repo, "feat");
    git::add_worktree(&repo, &path, "feat", Some("main")).unwrap();
    git(&path, &["checkout", "-q", "--detach"]);
    fs::write(path.join("new.txt"), "x\n").unwrap();

    let worktrees = git::list_worktrees(&repo).unwrap();
    let detached = worktrees.iter().find(|w| !w.is_main).unwrap();
    assert_eq!(detached.branch, None);
    let head = detached.head.clone().unwrap();
    assert_eq!(detached.label(), format!("detached {}", &head[..7]));
    assert_eq!(git::changed_files(&path, Some("main")).unwrap().len(), 1);
}
