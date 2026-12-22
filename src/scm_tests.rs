use std::collections::{BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use crate::diff::{FileStatus, Limits, LineKind};
use crate::git::tests::{git, repo};

fn read_now(repo: &Path) -> Read {
    read(
        repo,
        Some("main"),
        &HashSet::new(),
        &HashSet::new(),
        Limits::DEFAULT,
    )
    .unwrap()
}

fn names(files: &[FileDiff]) -> Vec<(String, FileStatus)> {
    files
        .iter()
        .map(|f| (f.path.to_string_lossy().into_owned(), f.status))
        .collect()
}

fn p(path: &str) -> PathBuf {
    PathBuf::from(path)
}

/// What Git itself says is staged and not, as `git diff` text, to check
/// actions against.
fn git_out(repo: &Path, args: &[&str]) -> String {
    git::run(repo, args).unwrap()
}

#[test]
fn reads_every_porcelain_v2_record() {
    let output: &[u8] = b"# branch.oid (initial)\0# branch.head main\0\
        1 .M N... 100644 100644 100644 aaaa aaaa plain name.txt\0\
        1 M. SC.. 160000 160000 160000 bbbb cccc vendor/lib\0\
        2 R. N... 100644 100644 100644 dddd dddd R100 new name.rs\0old name.rs\0\
        u UU N... 100644 100644 100644 100644 e1 e2 e3 both.txt\0\
        u DU N... 100644 000000 100644 100644 e1 e2 e3 gone by us.txt\0\
        ? new file\0\
        ? nested/\0\
        ! ignored.log\0";
    let status = parse_status(output);
    assert!(!status.born);
    assert_eq!(status.untracked, vec![p("new file")]);
    assert_eq!(status.submodules, HashSet::from([p("vendor/lib")]));
    assert_eq!(
        status.conflicts,
        vec![
            Conflict {
                path: p("both.txt"),
                code: *b"UU"
            },
            Conflict {
                path: p("gone by us.txt"),
                code: *b"DU"
            },
        ]
    );
    assert_eq!(status.conflicts[1].describe(), "Deleted by us");
    // A commit means born; no headers at all also counts as born.
    assert!(parse_status(b"# branch.oid 0123abcd\0").born);
    assert!(parse_status(b"").born);
}

#[test]
fn reads_the_branch_and_how_far_ahead_it_is() {
    // The branch, to be compared with origin later; the upstream Git
    // reports isn't what the push button pushes to, so it's not used.
    let tracking = parse_status(
        b"# branch.oid 0123\0# branch.head feat\0# branch.upstream upstream/feat\0# branch.ab +0 -0\0",
    );
    assert_eq!(
        tracking.unpushed,
        Unpushed::NotOnRemote {
            branch: "feat".into(),
            commits: 0
        }
    );
    let detached = parse_status(b"# branch.oid 0123\0# branch.head (detached)\0");
    assert_eq!(detached.unpushed, Unpushed::Unknown);
    let unborn = parse_status(b"# branch.oid (initial)\0# branch.head main\0");
    assert_eq!(unborn.unpushed, Unpushed::Unknown);
}

/// Against a real remote: the commits a push would send, on a branch that
/// tracks one and on one that isn't there yet.
#[test]
fn counts_the_commits_a_push_would_send() {
    let (dir, repo) = repo();
    let unpushed = |repo: &Path| read_now(repo).local.status.unpushed;
    // No origin: nothing to count against.
    assert_eq!(unpushed(&repo), Unpushed::Unknown);
    let remote = dir.path().join("remote.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", remote.to_str().unwrap()],
    );
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    let main = git_out(&repo, &["branch", "--show-current"])
        .trim()
        .to_string();
    git(&repo, &["push", "-q", "-u", "origin", "HEAD"]);
    let tracking = |ahead| Unpushed::Tracking {
        upstream: format!("origin/{main}"),
        ahead,
        behind: 0,
    };
    assert_eq!(unpushed(&repo), tracking(0));
    commit_file(&repo, "a.txt", "a\n");
    commit_file(&repo, "b.txt", "b\n");
    assert_eq!(unpushed(&repo), tracking(2));

    // A new branch: its commit and the two above, which origin has
    // nowhere either.
    git(&repo, &["checkout", "-q", "-b", "feat"]);
    commit_file(&repo, "c.txt", "c\n");
    assert_eq!(
        unpushed(&repo),
        Unpushed::NotOnRemote {
            branch: "feat".into(),
            commits: 3
        }
    );
    git(&repo, &["push", "-q", "-u", "origin", "HEAD"]);
    assert_eq!(
        unpushed(&repo),
        Unpushed::Tracking {
            upstream: "origin/feat".into(),
            ahead: 0,
            behind: 0
        }
    );

    // Tracking another remote, up to date with it but a commit ahead of
    // origin: the count is what a push to origin sends.
    let other = dir.path().join("other.git");
    git(
        dir.path(),
        &["init", "-q", "--bare", other.to_str().unwrap()],
    );
    git(
        &repo,
        &["remote", "add", "upstream", other.to_str().unwrap()],
    );
    commit_file(&repo, "d.txt", "d\n");
    git(&repo, &["push", "-q", "-u", "upstream", "HEAD"]);
    assert_eq!(
        unpushed(&repo),
        Unpushed::Tracking {
            upstream: "origin/feat".into(),
            ahead: 1,
            behind: 0
        }
    );
}

#[test]
fn staged_and_unstaged_parts_of_one_file_show_in_both() {
    let (_dir, repo) = repo();
    fs::write(repo.join("README.md"), "hello\nstaged\n").unwrap();
    git(&repo, &["add", "README.md"]);
    fs::write(repo.join("README.md"), "hello\nstaged\nunstaged\nmore\n").unwrap();
    fs::write(repo.join("new.txt"), "a\nb\n").unwrap();
    let read = read_now(&repo);
    let local = &read.local;
    assert!(local.status.born);
    assert_eq!(
        names(local.staged()),
        vec![("README.md".into(), FileStatus::Modified)]
    );
    assert_eq!(
        names(local.unstaged()),
        vec![
            ("new.txt".into(), FileStatus::Untracked),
            ("README.md".into(), FileStatus::Modified),
        ]
    );
    assert_eq!(local.staged()[0].additions, 1);
    assert_eq!(local.unstaged()[1].additions, 2);
    assert!(local.staged()[0].new_from_index);
    assert!(!local.unstaged()[1].new_from_index);
    assert_eq!(local.section(0), Section::Staged);
    assert_eq!(local.section(1), Section::Unstaged);
    // The review since main has both, and the new file once.
    assert_eq!(read.since.as_ref().unwrap().files.len(), 2);
    let new = read
        .since
        .as_ref()
        .unwrap()
        .files
        .iter()
        .find(|f| f.path == p("new.txt"))
        .unwrap();
    assert_eq!(new.additions, 2);
}

#[test]
fn a_staged_file_is_coloured_from_the_index_not_the_disk() {
    let (_dir, repo) = repo();
    fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();
    git(&repo, &["add", "main.rs"]);
    git(&repo, &["commit", "-qm", "main"]);
    fs::write(repo.join("main.rs"), "fn main() {}\nstruct Staged;\n").unwrap();
    git(&repo, &["add", "main.rs"]);
    // On disk the new line is a comment, which colours differently.
    fs::write(repo.join("main.rs"), "fn main() {}\n// struct Staged;\n").unwrap();
    let read = read_now(&repo);
    let staged = read.local.staged();
    let cache = std::sync::Mutex::new(diff::ColorCache::default());
    let colors = diff::syntax_colors(&repo, staged, &cache);
    let line = &staged[0].hunks[0].lines[1];
    assert_eq!(line.text, "struct Staged;");
    let spans = colors[0].as_ref().unwrap()[0][1].clone();
    // `struct` is coloured as a keyword: the index's line, not the
    // comment on disk, which would be one span over the whole line.
    assert!(spans.len() > 1, "{spans:?}");
}

#[test]
fn conflicts_are_listed_alone_and_their_diffs_skipped() {
    let (_dir, repo) = repo();
    fs::write(repo.join("both.txt"), "base\n").unwrap();
    fs::write(repo.join("after.txt"), "one\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-qm", "base"]);
    git(&repo, &["switch", "-qc", "other"]);
    fs::write(repo.join("both.txt"), "theirs\n").unwrap();
    git(&repo, &["commit", "-qam", "theirs"]);
    git(&repo, &["switch", "-q", "main"]);
    fs::write(repo.join("both.txt"), "ours\n").unwrap();
    git(&repo, &["commit", "-qam", "ours"]);
    let merge = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "user.name=T",
            "-c",
            "user.email=t@example.invalid",
            "merge",
            "-q",
            "other",
        ])
        .output()
        .unwrap();
    assert!(!merge.status.success());
    fs::write(repo.join("untracked.txt"), "kept\n").unwrap();
    let read = read_now(&repo);
    let new = unstaged_file(&read.local, "untracked.txt");
    assert_eq!(new.additions, 1);
    assert!(hunks_allowed(new));
    // A file after the conflicted one, whose lines must stay its own.
    fs::write(repo.join("after.txt"), "one\ntwo\n").unwrap();
    let read = read_now(&repo);
    let local = &read.local;
    assert_eq!(local.status.conflicts.len(), 1);
    assert_eq!(local.status.conflicts[0].path, p("both.txt"));
    assert!(
        local.files.iter().all(|f| f.path != p("both.txt")),
        "{:?}",
        names(&local.files)
    );
    let after = local
        .unstaged()
        .iter()
        .find(|f| f.path == p("after.txt"))
        .unwrap();
    assert_eq!((after.additions, after.deletions), (1, 0));
    assert!(has_conflict_markers(&repo, Path::new("both.txt")));
    fs::write(repo.join("both.txt"), "resolved\n").unwrap();
    assert!(!has_conflict_markers(&repo, Path::new("both.txt")));
    stage(&repo, &[p("both.txt")]).unwrap();
    assert!(read_now(&repo).local.status.conflicts.is_empty());
}

#[test]
fn the_parser_skips_combined_diffs() {
    let output = "diff --git a/a.txt b/a.txt\n\
        index 1111111..2222222 100644\n\
        --- a/a.txt\n\
        +++ b/a.txt\n\
        @@ -1 +1 @@\n\
        -old\n\
        +new\n\
        diff --cc both.txt\n\
        index 3333333,4444444..0000000\n\
        @@@ -1,1 -1,1 +1,5 @@@\n\
        ++<<<<<<< HEAD\n\
        + ours\n\
        * Unmerged path other.txt\n\
        diff --git a/b.txt b/b.txt\n\
        @@ -1 +1,2 @@\n\
        +x\n";
    let files = diff::parse(output);
    assert_eq!(files.len(), 2);
    assert_eq!((files[0].additions, files[0].deletions), (1, 1));
    assert_eq!(files[0].hunks.len(), 1);
    assert_eq!(files[1].path, p("b.txt"));
}

#[test]
fn before_the_first_commit_unstaging_takes_files_out_of_the_index() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().canonicalize().unwrap();
    git(&repo, &["init", "-q"]);
    fs::write(repo.join("a.txt"), "a\n").unwrap();
    fs::write(repo.join("b.txt"), "b\n").unwrap();
    stage(&repo, &[p("a.txt"), p("b.txt")]).unwrap();
    let read = read_now(&repo);
    assert!(!read.local.status.born);
    assert_eq!(read.local.staged, 2);
    assert_eq!(read.local.staged()[0].status, FileStatus::Added);
    // Edited after staging, so what's staged differs from the disk.
    fs::write(repo.join("a.txt"), "a\nmore\n").unwrap();
    unstage(&repo, &[p("a.txt")], false).unwrap();
    let read = read_now(&repo);
    assert_eq!(
        names(read.local.staged()),
        vec![("b.txt".into(), FileStatus::Added)]
    );
    assert_eq!(
        names(read.local.unstaged()),
        vec![("a.txt".into(), FileStatus::Untracked)]
    );
    assert_eq!(fs::read_to_string(repo.join("a.txt")).unwrap(), "a\nmore\n");
}

#[test]
fn a_rename_is_one_row_and_unstages_by_both_names() {
    let (_dir, repo) = repo();
    git(&repo, &["mv", "README.md", "READ.md"]);
    let read = read_now(&repo);
    let staged = read.local.staged();
    assert_eq!(names(staged), vec![("READ.md".into(), FileStatus::Renamed)]);
    assert_eq!(staged[0].old_path, Some(p("README.md")));
    let both: Vec<PathBuf> = unstage_names(&staged[0]).collect();
    unstage(&repo, &both, true).unwrap();
    let read = read_now(&repo);
    assert_eq!(read.local.staged, 0);
    assert_eq!(
        names(read.local.unstaged()),
        vec![
            ("READ.md".into(), FileStatus::Untracked),
            ("README.md".into(), FileStatus::Deleted),
        ]
    );
}

#[test]
fn odd_names_mean_only_themselves() {
    let (_dir, repo) = repo();
    let odd = ["*", "-rf", "a\nb", " space ", ":(glob)x", "[ab]"];
    for name in odd {
        fs::write(repo.join(name), "x\n").unwrap();
    }
    fs::write(repo.join("plain.txt"), "x\n").unwrap();
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt as _;
        // Not UTF-8; APFS refuses such names, so only where the disk allows.
        let name = std::ffi::OsStr::from_bytes(b"caf\xe9");
        fs::write(repo.join(name), "x\n")
            .is_ok()
            .then(|| PathBuf::from(name))
    };
    // `*` stages only the file called `*`.
    stage(&repo, &[p("*")]).unwrap();
    let staged = read_now(&repo).local;
    assert_eq!(
        names(staged.staged()),
        vec![("*".into(), FileStatus::Added)]
    );
    let mut all: Vec<PathBuf> = odd.iter().map(|n| p(n)).collect();
    #[cfg(unix)]
    all.extend(bytes.clone());
    stage(&repo, &all).unwrap();
    let local = read_now(&repo).local;
    assert_eq!(local.staged, all.len());
    assert_eq!(
        names(local.unstaged()),
        vec![("plain.txt".into(), FileStatus::Untracked)]
    );
    unstage(&repo, &all, true).unwrap();
    assert_eq!(read_now(&repo).local.staged, 0);
    // Discarding new files sends them to the Trash.
    let trash: Vec<Discard> = all.iter().cloned().map(Discard::Trash).collect();
    discard(&repo, &trash).unwrap();
    for path in &all {
        assert!(!repo.join(path).exists(), "{path:?}");
    }
    assert!(repo.join("plain.txt").exists());
}

#[test]
fn a_held_index_lock_is_waited_for_then_reported_and_never_deleted() {
    let (_dir, repo) = repo();
    fs::write(repo.join("README.md"), "changed\n").unwrap();
    let lock = repo.join(".git/index.lock");
    fs::write(&lock, "").unwrap();
    let error = stage(&repo, &[p("README.md")]).unwrap_err();
    assert!(format!("{error:#}").contains("index.lock"), "{error:#}");
    assert!(lock.exists(), "the lock is someone else's");

    // Let go during the wait: the action goes through.
    let releaser = {
        let lock = lock.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            fs::remove_file(lock).unwrap();
        })
    };
    stage(&repo, &[p("README.md")]).unwrap();
    releaser.join().unwrap();
    assert_eq!(read_now(&repo).local.staged, 1);
}

fn trashed_with(name: &str) -> Vec<Vec<u8>> {
    crate::file_ops::TRASHED
        .lock()
        .unwrap()
        .iter()
        .filter(|(n, _)| n.file_name() == Some(name.as_ref()))
        .map(|(_, bytes)| bytes.clone())
        .collect()
}

#[test]
fn discard_keeps_whats_staged_and_a_copy_in_the_trash() {
    let (_dir, repo) = repo();
    let name = "discard-keeps-a-copy.txt";
    fs::write(repo.join(name), "one\n").unwrap();
    git(&repo, &["add", name]);
    git(&repo, &["commit", "-qm", "file"]);
    fs::write(repo.join(name), "one\nstaged\n").unwrap();
    git(&repo, &["add", name]);
    fs::write(repo.join(name), "one\nstaged\nthrown away\n").unwrap();
    let local = read_now(&repo).local;
    let file = local.unstaged().iter().find(|f| f.path == p(name)).unwrap();
    discard(&repo, &[Discard::of(file)]).unwrap();
    assert_eq!(
        fs::read_to_string(repo.join(name)).unwrap(),
        "one\nstaged\n"
    );
    assert_eq!(read_now(&repo).local.staged, 1);
    assert!(trashed_with(name).contains(&b"one\nstaged\nthrown away\n".to_vec()));

    // A deleted file comes back, with nothing to copy.
    fs::remove_file(repo.join("README.md")).unwrap();
    discard(&repo, &[Discard::Restore(p("README.md"))]).unwrap();
    assert_eq!(
        fs::read_to_string(repo.join("README.md")).unwrap(),
        "hello\n"
    );
}

#[test]
fn an_intended_file_is_trashed_and_leaves_the_index() {
    let (_dir, repo) = repo();
    fs::write(repo.join("later.txt"), "x\n").unwrap();
    git(&repo, &["add", "-N", "later.txt"]);
    let local = read_now(&repo).local;
    let file = &local.unstaged()[0];
    assert_eq!(file.status, FileStatus::Added);
    assert_eq!(Discard::of(file), Discard::TrashIntended(p("later.txt")));
    discard(&repo, &[Discard::of(file)]).unwrap();
    assert!(!repo.join("later.txt").exists());
    assert!(read_now(&repo).local.files.is_empty());
}

// ---------- Hunks ----------

/// A file with lines `0..n`, each `line i`, ending as `ending` says.
fn numbered(n: usize, eol: &str) -> String {
    (0..n).map(|i| format!("line {i}{eol}")).collect()
}

fn unstaged_file<'a>(local: &'a Local, name: &str) -> &'a FileDiff {
    local.unstaged().iter().find(|f| f.path == p(name)).unwrap()
}

fn staged_file<'a>(local: &'a Local, name: &str) -> &'a FileDiff {
    local.staged().iter().find(|f| f.path == p(name)).unwrap()
}

fn commit_file(repo: &Path, name: &str, text: &str) {
    fs::write(repo.join(name), text).unwrap();
    git(repo, &["add", name]);
    git(repo, &["commit", "-qm", name]);
}

#[test]
fn hunks_stage_unstage_and_discard_one_at_a_time() {
    let (_dir, repo) = repo();
    commit_file(&repo, "f.txt", &numbered(40, "\n"));
    let mut text = numbered(40, "\n").replace("line 2\n", "line 2 changed\n");
    text = text.replace("line 30\n", "line 30 changed\n");
    fs::write(repo.join("f.txt"), &text).unwrap();

    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    assert!(hunks_allowed(file));
    assert_eq!(file.hunks.len(), 2);
    apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Stage,
        true,
        &file.hunks[1],
        1,
        None,
    )
    .unwrap();
    let staged = git_out(&repo, &["diff", "--cached"]);
    assert!(staged.contains("+line 30 changed") && !staged.contains("line 2 changed"));

    // Unstaging it puts it back.
    let local = read_now(&repo).local;
    let file = staged_file(&local, "f.txt");
    apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Unstage,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap();
    assert_eq!(git_out(&repo, &["diff", "--cached"]), "");

    // Discarding the first leaves only the second on disk.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Discard,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap();
    let disk = fs::read_to_string(repo.join("f.txt")).unwrap();
    assert!(disk.contains("line 2\n") && disk.contains("line 30 changed\n"));
    assert!(trashed_with("f.txt").iter().any(|b| b == text.as_bytes()));
}

/// Git writes only whole seconds in the index, so an edit of the same size
/// in the same second as a `git add` looks unchanged there. It compares the
/// contents if the index is no newer than the file, which goes for
/// Heatblast's copy of the index only if that keeps its time.
#[test]
fn an_edit_in_the_same_second_as_git_add_shows() {
    let (_dir, repo) = repo();
    // The time a file was changed at can't be set, unlike when it was written.
    git(&repo, &["config", "core.trustctime", "false"]);
    let second = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
    let written_then = |path: PathBuf| {
        let file = fs::File::options().write(true).open(path).unwrap();
        file.set_modified(second).unwrap();
    };
    fs::write(repo.join("f.txt"), "line one\n").unwrap();
    written_then(repo.join("f.txt"));
    git(&repo, &["add", "f.txt"]);
    git(&repo, &["commit", "-qm", "f"]);
    fs::write(repo.join("f.txt"), "line two\n").unwrap();
    written_then(repo.join("f.txt"));
    written_then(repo.join(".git/index"));

    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    act(&repo, file, HunkAction::Stage, 0, None).unwrap();
    assert_eq!(index_text(&repo, "f.txt"), "line two\n");
}

#[test]
fn a_hunk_changed_since_shown_is_refused() {
    let (_dir, repo) = repo();
    commit_file(&repo, "f.txt", &numbered(10, "\n"));
    fs::write(
        repo.join("f.txt"),
        numbered(10, "\n").replace("line 5\n", "five\n"),
    )
    .unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt").clone();
    fs::write(
        repo.join("f.txt"),
        numbered(10, "\n").replace("line 5\n", "FIVE\n"),
    )
    .unwrap();
    let error = apply_hunk(
        &repo,
        &HunkFile::of(&file),
        HunkAction::Stage,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
    assert_eq!(git_out(&repo, &["diff", "--cached"]), "");
}

#[test]
fn crlf_and_a_missing_final_newline_stage_exactly() {
    let (_dir, repo) = repo();
    git(&repo, &["config", "core.autocrlf", "false"]);
    commit_file(&repo, "dos.txt", &numbered(20, "\r\n"));
    let mut text = numbered(20, "\r\n").replace("line 1\r\n", "one\r\n");
    text.push_str("no newline");
    fs::write(repo.join("dos.txt"), &text).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "dos.txt");
    assert_eq!(file.hunks.len(), 2);
    assert!(file.hunks[1].lines.iter().any(|l| l.kind == LineKind::Note));
    for _ in 0..2 {
        let local = read_now(&repo).local;
        let file = unstaged_file(&local, "dos.txt");
        apply_hunk(
            &repo,
            &HunkFile::of(file),
            HunkAction::Stage,
            true,
            &file.hunks[0],
            0,
            None,
        )
        .unwrap();
    }
    let staged = git::run_bytes(&repo, &["show", ":dos.txt"]).unwrap();
    assert_eq!(staged, text.as_bytes());
}

#[test]
fn neighbouring_and_repeated_hunks_go_to_the_right_place() {
    let (_dir, repo) = repo();
    // The same lines twice, far enough apart for two hunks that look alike.
    let block = "a\nb\nc\nd\ne\nf\ng\n";
    let base = format!("{block}{}{block}", numbered(10, "\n"));
    commit_file(&repo, "same.txt", &base);
    let edited = base.replace("d\n", "D\n");
    fs::write(repo.join("same.txt"), &edited).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "same.txt");
    assert_eq!(file.hunks.len(), 2);
    // Only the line numbers in the headers tell them apart.
    apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Stage,
        true,
        &file.hunks[1],
        1,
        None,
    )
    .unwrap();
    let staged = String::from_utf8(git::run_bytes(&repo, &["show", ":same.txt"]).unwrap()).unwrap();
    let expected = format!(
        "{block}{}{}",
        numbered(10, "\n"),
        block.replace("d\n", "D\n")
    );
    assert_eq!(staged, expected);

    // Two changes three lines apart share a hunk, and stage together.
    commit_file(&repo, "near.txt", &numbered(20, "\n"));
    let near = numbered(20, "\n")
        .replace("line 5\n", "five\n")
        .replace("line 9\n", "nine\n");
    fs::write(repo.join("near.txt"), &near).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "near.txt");
    assert_eq!(file.hunks.len(), 1);
    apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Stage,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap();
    assert_eq!(
        git::run_bytes(&repo, &["show", ":near.txt"]).unwrap(),
        near.as_bytes()
    );
}

#[test]
fn whole_file_only_for_binary_symlinks_and_lfs() {
    let (_dir, repo) = repo();
    fs::write(repo.join("new.txt"), "x\n").unwrap();
    fs::write(repo.join("bin.dat"), b"\0\x01\x02").unwrap();
    git(&repo, &["add", "bin.dat"]);
    git(&repo, &["commit", "-qm", "bin"]);
    fs::write(repo.join("bin.dat"), b"\0\x01\x03").unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("a", repo.join("link")).unwrap();
        git(&repo, &["add", "link"]);
        git(&repo, &["commit", "-qm", "link"]);
        fs::remove_file(repo.join("link")).unwrap();
        std::os::unix::fs::symlink("b", repo.join("link")).unwrap();
    }
    let local = read_now(&repo).local;
    assert!(hunks_allowed(unstaged_file(&local, "new.txt")));
    assert!(!hunks_allowed(unstaged_file(&local, "bin.dat")));
    #[cfg(unix)]
    assert!(!hunks_allowed(unstaged_file(&local, "link")));

    // Git LFS: the diff is of a pointer, so a hunk of it means nothing.
    fs::write(repo.join(".gitattributes"), "*.psd filter=lfs\n").unwrap();
    commit_file(&repo, "art.psd", "version x\noid 1\n");
    fs::write(repo.join("art.psd"), "version x\noid 2\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "art.psd");
    let error = apply_hunk(
        &repo,
        &HunkFile::of(file),
        HunkAction::Stage,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap_err();
    assert!(error.to_string().contains("Git LFS"), "{error:#}");
}

/// The changed lines of `hunk` whose text passes `keep`, by their place.
fn pick(hunk: &Hunk, keep: impl Fn(&str) -> bool) -> BTreeSet<usize> {
    hunk.lines
        .iter()
        .enumerate()
        .filter(|(_, l)| matches!(l.kind, LineKind::Added | LineKind::Removed) && keep(&l.text))
        .map(|(ix, _)| ix)
        .collect()
}

fn index_text(repo: &Path, name: &str) -> String {
    String::from_utf8(git::run_bytes(repo, &["show", &format!(":{name}")]).unwrap()).unwrap()
}

fn act(
    repo: &Path,
    file: &FileDiff,
    action: HunkAction,
    h: usize,
    picked: Option<&BTreeSet<usize>>,
) -> Result<()> {
    apply_hunk(
        repo,
        &HunkFile::of(file),
        action,
        true,
        &file.hunks[h],
        h,
        picked,
    )
}

#[test]
fn picked_lines_stage_unstage_and_discard_on_their_own() {
    let (_dir, repo) = repo();
    commit_file(&repo, "f.txt", "a\nb\nc\nd\n");
    fs::write(repo.join("f.txt"), "a\nB\nc\nD\ne\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    assert_eq!(file.hunks.len(), 1);
    // Only b → B: d stays, D and e aren't added.
    let picked = pick(&file.hunks[0], |t| t == "b" || t == "B");
    act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "f.txt"), "a\nB\nc\nd\n");
    assert_eq!(
        fs::read_to_string(repo.join("f.txt")).unwrap(),
        "a\nB\nc\nD\ne\n"
    );

    // The added line at the end on its own.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    let picked = pick(&file.hunks[0], |t| t == "e");
    act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "f.txt"), "a\nB\nc\nd\ne\n");

    // Unstaging only B puts b back and keeps e staged.
    let local = read_now(&repo).local;
    let file = staged_file(&local, "f.txt");
    let picked = pick(&file.hunks[0], |t| t == "b" || t == "B");
    act(&repo, file, HunkAction::Unstage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "f.txt"), "a\nb\nc\nd\ne\n");

    // Discarding only D on disk: d comes back there, B stays.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "f.txt");
    let picked = pick(&file.hunks[0], |t| t == "d" || t == "D");
    act(&repo, file, HunkAction::Discard, 0, Some(&picked)).unwrap();
    assert_eq!(
        fs::read_to_string(repo.join("f.txt")).unwrap(),
        "a\nB\nc\nd\ne\n"
    );
    assert_eq!(index_text(&repo, "f.txt"), "a\nb\nc\nd\ne\n");
    assert!(
        trashed_with("f.txt")
            .iter()
            .any(|b| b == b"a\nB\nc\nD\ne\n")
    );
}

#[test]
fn new_files_go_by_hunk_and_by_line() {
    let (_dir, repo) = repo();
    fs::write(repo.join("new.txt"), "one\ntwo\nthree\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "new.txt");
    assert_eq!(file.status, FileStatus::Untracked);
    let picked = pick(&file.hunks[0], |t| t != "two");
    act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "new.txt"), "one\nthree\n");
    assert_eq!(
        fs::read_to_string(repo.join("new.txt")).unwrap(),
        "one\ntwo\nthree\n"
    );

    // Staged and new: unstaging a line of it keeps the rest staged.
    let local = read_now(&repo).local;
    let file = staged_file(&local, "new.txt");
    assert_eq!(file.status, FileStatus::Added);
    let picked = pick(&file.hunks[0], |t| t == "one");
    act(&repo, file, HunkAction::Unstage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "new.txt"), "three\n");
    // All of what's staged, as a hunk: out of the index, still on disk.
    let local = read_now(&repo).local;
    act(
        &repo,
        staged_file(&local, "new.txt"),
        HunkAction::Unstage,
        0,
        None,
    )
    .unwrap();
    assert_eq!(git_out(&repo, &["ls-files", "new.txt"]), "");
    assert!(repo.join("new.txt").exists());

    // Discarding a line of a new file: gone from disk, a copy in the Trash.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "new.txt");
    let picked = pick(&file.hunks[0], |t| t == "two");
    act(&repo, file, HunkAction::Discard, 0, Some(&picked)).unwrap();
    assert_eq!(
        fs::read_to_string(repo.join("new.txt")).unwrap(),
        "one\nthree\n"
    );
    assert_eq!(git_out(&repo, &["ls-files", "new.txt"]), "");

    // A whole new file staged as its hunk, with no final newline.
    fs::write(repo.join("tail.txt"), "x\ny").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "tail.txt");
    assert!(file.hunks[0].lines.iter().any(|l| l.kind == LineKind::Note));
    act(&repo, file, HunkAction::Stage, 0, None).unwrap();
    assert_eq!(index_text(&repo, "tail.txt"), "x\ny");
}

#[test]
fn a_new_file_git_converts_is_said_so_not_changed_since_shown() {
    let (_dir, repo) = repo();
    fs::write(repo.join(".gitattributes"), "*.txt text eol=lf\n").unwrap();
    commit_file(&repo, ".gitattributes", "*.txt text eol=lf\n");
    fs::write(repo.join("dos.txt"), "one\r\ntwo\r\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "dos.txt");
    let picked = pick(&file.hunks[0], |t| t.starts_with("one"));
    let error = act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap_err();
    assert!(error.downcast_ref::<ChangedSinceShown>().is_none());
    assert!(error.to_string().contains("line endings"), "{error:#}");
}

#[test]
fn deleted_files_go_by_line() {
    let (_dir, repo) = repo();
    commit_file(&repo, "gone.txt", "a\nb\nc\n");
    fs::remove_file(repo.join("gone.txt")).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "gone.txt");
    assert_eq!(file.status, FileStatus::Deleted);
    assert!(hunks_allowed(file));
    // Staging the removal of b only.
    let picked = pick(&file.hunks[0], |t| t == "b");
    act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "gone.txt"), "a\nc\n");

    // Discarding the removal of c brings back a file of c alone, from
    // what's staged.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "gone.txt");
    let picked = pick(&file.hunks[0], |t| t == "c");
    act(&repo, file, HunkAction::Discard, 0, Some(&picked)).unwrap();
    assert_eq!(fs::read_to_string(repo.join("gone.txt")).unwrap(), "c\n");

    // A staged deletion: unstaging one removed line stages a file of it.
    commit_file(&repo, "rm.txt", "x\ny\n");
    git(&repo, &["rm", "-q", "rm.txt"]);
    let local = read_now(&repo).local;
    let file = staged_file(&local, "rm.txt");
    let picked = pick(&file.hunks[0], |t| t == "y");
    act(&repo, file, HunkAction::Unstage, 0, Some(&picked)).unwrap();
    assert_eq!(index_text(&repo, "rm.txt"), "y\n");
    // All of a deletion, staged as its hunk, takes the file out.
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "rm.txt");
    act(&repo, file, HunkAction::Stage, 0, None).unwrap();
    assert_eq!(git_out(&repo, &["ls-files", "rm.txt"]), "");
}

#[test]
fn a_staged_rename_keeps_its_name_when_a_hunk_is_unstaged() {
    let (_dir, repo) = repo();
    commit_file(&repo, "old.txt", &numbered(30, "\n"));
    git(&repo, &["mv", "old.txt", "new.txt"]);
    let edited = numbered(30, "\n")
        .replace("line 3\n", "three\n")
        .replace("line 25\n", "twenty-five\n");
    fs::write(repo.join("new.txt"), &edited).unwrap();
    git(&repo, &["add", "new.txt"]);
    let local = read_now(&repo).local;
    let file = staged_file(&local, "new.txt");
    assert_eq!(file.status, FileStatus::Renamed);
    assert!(hunks_allowed(file));
    assert_eq!(file.hunks.len(), 2);
    act(&repo, file, HunkAction::Unstage, 1, None).unwrap();
    assert_eq!(
        index_text(&repo, "new.txt"),
        numbered(30, "\n").replace("line 3\n", "three\n")
    );
    assert_eq!(git_out(&repo, &["ls-files", "old.txt"]), "");
    // And a picked line of the other.
    let local = read_now(&repo).local;
    let file = staged_file(&local, "new.txt");
    let picked = pick(&file.hunks[0], |t| t == "three");
    act(&repo, file, HunkAction::Unstage, 0, Some(&picked)).unwrap();
    let index = index_text(&repo, "new.txt");
    // Only the added line leaves; the removal of line 3 stays staged.
    assert_eq!(index, numbered(30, "\n").replace("line 3\n", ""));
    assert_eq!(fs::read_to_string(repo.join("new.txt")).unwrap(), edited);
}

#[test]
fn a_mode_change_stays_with_the_file() {
    let (_dir, repo) = repo();
    commit_file(&repo, "run.sh", "echo a\n");
    fs::write(repo.join("run.sh"), "echo b\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(repo.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    let local = read_now(&repo).local;
    act(
        &repo,
        unstaged_file(&local, "run.sh"),
        HunkAction::Stage,
        0,
        None,
    )
    .unwrap();
    assert_eq!(index_text(&repo, "run.sh"), "echo b\n");
    let staged = git_out(&repo, &["ls-files", "-s", "run.sh"]);
    assert!(staged.starts_with("100644 "), "{staged}");
}

#[test]
fn long_and_non_utf8_lines_are_matched_byte_for_byte() {
    let (_dir, repo) = repo();
    let long = "x".repeat(10_000);
    commit_file(&repo, "long.txt", &format!("{long}\nend\n"));
    fs::write(repo.join("long.txt"), format!("{long}y\nend\n")).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "long.txt").clone();
    assert!(file.hunks[0].lines.iter().any(|l| l.cut));
    assert!(hunks_allowed(&file));
    // The end of the long line changes where it isn't shown: refused.
    fs::write(repo.join("long.txt"), format!("{long}z\nend\n")).unwrap();
    let error = act(&repo, &file, HunkAction::Stage, 0, None).unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
    let local = read_now(&repo).local;
    act(
        &repo,
        unstaged_file(&local, "long.txt"),
        HunkAction::Stage,
        0,
        None,
    )
    .unwrap();
    assert_eq!(index_text(&repo, "long.txt"), format!("{long}z\nend\n"));

    // Two different bytes that aren't UTF-8 read the same once shown.
    fs::write(repo.join("bytes.txt"), b"a\n").unwrap();
    git(&repo, &["add", "bytes.txt"]);
    git(&repo, &["commit", "-qm", "bytes"]);
    fs::write(repo.join("bytes.txt"), b"a\xff\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "bytes.txt").clone();
    fs::write(repo.join("bytes.txt"), b"a\xfe\n").unwrap();
    let error = act(&repo, &file, HunkAction::Stage, 0, None).unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
}

#[test]
fn a_line_with_no_final_newline_goes_with_its_neighbour() {
    let (_dir, repo) = repo();
    commit_file(&repo, "t.txt", "a");
    fs::write(repo.join("t.txt"), "a\nb\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "t.txt");
    // Adding b alone would need a newline after a that isn't picked.
    let picked = pick(&file.hunks[0], |t| t == "b");
    let error = act(&repo, file, HunkAction::Stage, 0, Some(&picked)).unwrap_err();
    assert!(error.to_string().contains("no newline"), "{error:#}");
    assert_eq!(index_text(&repo, "t.txt"), "a");
    // With the line beside it, it goes.
    let all = pick(&file.hunks[0], |_| true);
    act(&repo, file, HunkAction::Stage, 0, Some(&all)).unwrap();
    assert_eq!(index_text(&repo, "t.txt"), "a\nb\n");
}

/// A tiny seeded generator, so a failure repeats.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        // xorshift64*
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Applies `hunk` to `text` by its own line numbers, forwards or in
/// reverse, checking the lines it replaces are the ones it says: an
/// applier independent of Git's, to check Git was given the right hunk.
/// With `picked`, only those changed lines are taken: one not picked stays
/// as the text already has it.
fn apply_by_hand(
    text: &[u8],
    hunk: &Hunk,
    reverse: bool,
    picked: Option<&BTreeSet<usize>>,
) -> Vec<u8> {
    let numbers: Vec<(usize, usize)> = hunk
        .header
        .split(' ')
        .skip(1)
        .take(2)
        .map(|part| {
            let mut parts = part[1..].split(',');
            let start: usize = parts.next().unwrap().parse().unwrap();
            let count: usize = parts.next().map_or(1, |c| c.parse().unwrap());
            (start, count)
        })
        .collect();
    let [(old_start, old_count), (new_start, new_count)] = numbers[..] else {
        panic!("bad header {}", hunk.header);
    };
    let (start, count) = if reverse {
        (new_start, new_count)
    } else {
        (old_start, old_count)
    };
    let (from_kind, to_kind) = if reverse {
        (LineKind::Added, LineKind::Removed)
    } else {
        (LineKind::Removed, LineKind::Added)
    };
    let taken = |ix: usize| picked.is_none_or(|p| p.contains(&ix));
    let side = |keep: &dyn Fn(usize, LineKind) -> bool| -> Vec<u8> {
        hunk.lines
            .iter()
            .enumerate()
            .filter(|&(ix, l)| l.kind == LineKind::Context || keep(ix, l.kind))
            .flat_map(|(_, l)| format!("{}\n", l.text).into_bytes())
            .collect()
    };
    let from = side(&|_, kind| kind == from_kind);
    // A line not taken stays as it is: kept if the text has it, still
    // missing if it doesn't.
    let to = side(&|ix, kind| (kind == to_kind) == taken(ix));
    let lines: Vec<&[u8]> = text.split_inclusive(|&b| b == b'\n').collect();
    let at = if count == 0 { start } else { start - 1 };
    assert_eq!(lines[at..at + count].concat(), from, "the hunk doesn't fit");
    [lines[..at].concat(), to, lines[at + count..].concat()].concat()
}

/// Random hunk steps on a file with repeated lines: each step changes
/// exactly the hunk chosen, on exactly one side. Stage and Unstage never
/// touch the disk and Discard never touches the index, so what's staged
/// plus what isn't always adds up to HEAD → disk.
#[test]
fn random_hunk_and_line_steps_change_exactly_what_was_chosen() {
    let mut partial = 0;
    for seed in [7_u64, 42, 1234] {
        let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let (_dir, repo) = repo();
        let lines: Vec<String> = (0..120)
            .map(|i| format!("{}{}\n", ["x", "y", "z"][rng.below(3)], i % 7))
            .collect();
        commit_file(&repo, "r.txt", &lines.concat());
        let mut edited = lines.clone();
        for _ in 0..12 {
            let at = rng.below(edited.len());
            match rng.below(3) {
                0 => edited[at] = format!("changed {}\n", rng.next() % 100),
                1 => {
                    edited.remove(at);
                }
                _ => edited.insert(at, format!("inserted {}\n", rng.next() % 100)),
            }
        }
        fs::write(repo.join("r.txt"), edited.concat()).unwrap();
        let index_of = || git::run_bytes(&repo, &["show", ":r.txt"]).unwrap();
        let disk_of = || fs::read(repo.join("r.txt")).unwrap();
        let mut steps = 0;
        for step in 0..25 {
            let local = read_now(&repo).local;
            let staged = local.staged().first().filter(|f| hunks_allowed(f));
            let unstaged = local.unstaged().first().filter(|f| hunks_allowed(f));
            let (file, action) = match (staged, unstaged) {
                (None, None) => break,
                (Some(f), None) => (f, HunkAction::Unstage),
                (None, Some(f)) => (f, HunkAction::Stage),
                (Some(s), Some(u)) => match rng.below(6) {
                    0 | 1 => (s, HunkAction::Unstage),
                    2 => (u, HunkAction::Discard),
                    _ => (u, HunkAction::Stage),
                },
            };
            let ix = rng.below(file.hunks.len());
            let hunk = &file.hunks[ix];
            // Half the time, a few of its changed lines rather than all.
            let picked = (rng.below(2) == 0)
                .then(|| {
                    pick(hunk, |_| true)
                        .into_iter()
                        .filter(|_| rng.below(2) == 0)
                        .collect::<BTreeSet<_>>()
                })
                .filter(|p| !p.is_empty());
            let picked = picked.as_ref();
            partial += usize::from(picked.is_some());
            let (index, disk) = (index_of(), disk_of());
            let what = format!("seed {seed} step {step} {action:?} {picked:?}");
            apply_hunk(&repo, &HunkFile::of(file), action, true, hunk, ix, picked)
                .unwrap_or_else(|e| panic!("{what}: {e:#}"));
            match action {
                HunkAction::Stage => {
                    let expected = apply_by_hand(&index, hunk, false, picked);
                    assert_eq!(index_of(), expected, "{what}");
                    assert_eq!(disk_of(), disk, "{what}: staging touched the disk");
                }
                HunkAction::Unstage => {
                    let expected = apply_by_hand(&index, hunk, true, picked);
                    assert_eq!(index_of(), expected, "{what}");
                    assert_eq!(disk_of(), disk, "{what}: unstaging touched the disk");
                }
                HunkAction::Discard => {
                    let expected = apply_by_hand(&disk, hunk, true, picked);
                    assert_eq!(disk_of(), expected, "{what}");
                    assert_eq!(index_of(), index, "{what}: discarding touched the index");
                }
            }
            steps += 1;
        }
        assert!(steps >= 5, "seed {seed}: only {steps} steps ran");
    }
    assert!(partial >= 10, "only {partial} steps took picked lines");
}

#[test]
fn replacing_a_file_with_a_directory_never_recurses() {
    let (_dir, root) = repo();
    let path = p("README.md");
    let file = root.join(&path);
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let nested = file.join("important.txt");
    fs::write(&nested, "keep").unwrap();
    assert!(stage(&root, std::slice::from_ref(&path)).is_err());
    assert!(git_out(&root, &["diff", "--cached"]).is_empty());
    for action in [
        Discard::Restore(path.clone()),
        Discard::Trash(path.clone()),
        Discard::TrashIntended(path),
    ] {
        assert!(discard(&root, &[action]).is_err());
        assert_eq!(fs::read_to_string(&nested).unwrap(), "keep");
    }
}

#[test]
fn zero_context_config_still_allows_hunk_actions() {
    let (_dir, root) = repo();
    commit_file(&root, "test", "one\ntwo\nthree\n");
    git(&root, &["config", "diff.context", "0"]);
    fs::write(root.join("test"), "one\nnew\nthree\n").unwrap();
    let read = read_now(&root);
    let file = unstaged_file(&read.local, "test");
    apply_hunk(
        &root,
        &HunkFile::of(file),
        HunkAction::Stage,
        true,
        &file.hunks[0],
        0,
        None,
    )
    .unwrap();
    assert_eq!(index_text(&root, "test"), "one\nnew\nthree\n");
}

#[test]
fn conflict_scan_handles_long_lines_and_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let path = Path::new("file");
    fs::write(
        dir.path().join(path),
        format!(
            "{}\n<<<<<<< ours\r\n{}\n>>>>>>>\r\n",
            "a".repeat(8191),
            "z".repeat(2_000_000)
        ),
    )
    .unwrap();
    assert!(has_conflict_markers(dir.path(), path));
}

#[test]
fn oversized_patch_output_is_refused_without_using_a_partial_patch() {
    let (_dir, root) = repo();
    let mut cmd = git::command(&root);
    cmd.args(["show", "HEAD:README.md"]);
    assert!(git::execute_bounded(&mut cmd, None, git::TIMEOUT, 1).is_err());
}

#[test]
fn submodule_paths_are_literal_and_have_no_text_markers() {
    let (_dir, root) = repo();
    let module = p("-module[1]");
    fs::create_dir(root.join(&module)).unwrap();
    let head = git_out(&root, &["rev-parse", "HEAD"]);
    git(
        &root,
        &[
            "update-index",
            "--add",
            "--cacheinfo",
            &format!("160000,{},-module[1]", head.trim()),
        ],
    );
    assert!(!has_conflict_markers(&root, &module));
    check_stage_paths(&root, &[module]).unwrap();
}

#[test]
fn only_size_errors_suggest_staging_the_whole_file() {
    use std::io::{Error, ErrorKind};
    for kind in [
        ErrorKind::FileTooLarge,
        ErrorKind::TimedOut,
        ErrorKind::PermissionDenied,
    ] {
        let message = patch_read_error(Error::from(kind).into()).to_string();
        assert_eq!(message.contains("40 MiB"), kind == ErrorKind::FileTooLarge);
    }
}

/// An agent's write lands, at the worst moment: just after the copies
/// reach the Trash, before Git overwrites anything.
fn write_after_trash(path: PathBuf, text: impl Into<Vec<u8>>) {
    let text = text.into();
    crate::file_ops::AFTER_TRASH.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || fs::write(path, text).unwrap()));
    });
}

#[test]
fn a_discard_backs_up_its_files_in_one_folder_by_path() {
    let (_dir, repo) = repo();
    fs::create_dir_all(repo.join("src/deep")).unwrap();
    commit_file(&repo, "src/deep/one-folder.txt", "one\n");
    commit_file(&repo, "one-folder.txt", "top\n");
    fs::write(repo.join("src/deep/one-folder.txt"), "one\nthrown away\n").unwrap();
    fs::write(repo.join("one-folder.txt"), "top\nthrown away\n").unwrap();
    let local = read_now(&repo).local;
    let discards: Vec<Discard> = local.unstaged().iter().map(Discard::of).collect();
    assert_eq!(discards.len(), 2);
    discard(&repo, &discards).unwrap();
    let trashed: Vec<PathBuf> = crate::file_ops::TRASHED
        .lock()
        .unwrap()
        .iter()
        .filter(|(path, _)| path.file_name() == Some("one-folder.txt".as_ref()))
        .map(|(path, _)| path.clone())
        .collect();
    let folder = trashed[0].components().next().unwrap().as_os_str();
    assert!(
        folder.to_string_lossy().starts_with("Heatblast discard "),
        "{folder:?}"
    );
    let mut trashed = trashed.clone();
    trashed.sort();
    assert_eq!(
        trashed,
        [
            Path::new(folder).join("one-folder.txt"),
            Path::new(folder).join("src/deep/one-folder.txt"),
        ]
    );
}

#[test]
fn a_write_after_the_backup_stops_a_discard() {
    let (_dir, repo) = repo();
    commit_file(&repo, "late.txt", "one\n");
    fs::write(repo.join("late.txt"), "one\nshown\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "late.txt");
    write_after_trash(repo.join("late.txt"), "one\nshown\nan agent's write\n");
    let error = discard(&repo, &[Discard::of(file)]).unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
    assert_eq!(
        fs::read_to_string(repo.join("late.txt")).unwrap(),
        "one\nshown\nan agent's write\n"
    );

    // The same for a hunk: its lines elsewhere stay as written.
    commit_file(&repo, "hunk.txt", &numbered(10, "\n"));
    let shown = numbered(10, "\n").replace("line 2\n", "two\n");
    fs::write(repo.join("hunk.txt"), &shown).unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "hunk.txt");
    let written = shown.replace("line 8\n", "an agent's write\n");
    write_after_trash(repo.join("hunk.txt"), written.clone());
    let error = act(&repo, file, HunkAction::Discard, 0, None).unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
    assert_eq!(fs::read_to_string(repo.join("hunk.txt")).unwrap(), written);
}

#[test]
fn a_new_file_staged_since_shown_is_changed_since_shown() {
    let (_dir, repo) = repo();
    fs::write(repo.join("added.txt"), "one\ntwo\n").unwrap();
    let local = read_now(&repo).local;
    let file = unstaged_file(&local, "added.txt");
    assert_eq!(file.status, FileStatus::Untracked);
    git(&repo, &["add", "added.txt"]);
    let error = act(&repo, file, HunkAction::Stage, 0, None).unwrap_err();
    assert!(
        error.downcast_ref::<ChangedSinceShown>().is_some(),
        "{error:#}"
    );
}
