//! Files such as `.env` that every worktree of a project should have.
//!
//! The originals live in the main worktree. Each new worktree gets a symlink
//! to them, or a copy. Either way they are added to the repository's
//! `info/exclude`, so an agent's `git add .` can't commit them: a rule like
//! `node_modules/` in `.gitignore` matches a folder but not a symlink to one.
//! A file is shared into a worktree only once Git there is seen to ignore
//! it: a `.gitignore` rule such as `!.env` overrides `info/exclude`, and Git
//! never ignores a file it tracks. A path stays excluded after it's no
//! longer shared for as long as a worktree still has it, so a copied secret
//! never turns into an untracked file someone can commit.

use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::copy::{self, Failure, TopLink};
use crate::{git, safe_write};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShareMode {
    /// Every worktree sees the same file. Good for secrets and caches.
    #[default]
    Link,
    /// Each worktree gets its own copy. Good for a `.env` that needs a
    /// different port per worktree.
    Copy,
}

impl ShareMode {
    /// The other mode: what its button switches to.
    pub fn toggled(self) -> Self {
        match self {
            ShareMode::Link => ShareMode::Copy,
            ShareMode::Copy => ShareMode::Link,
        }
    }

    /// What its button says.
    pub fn label(self) -> &'static str {
        match self {
            ShareMode::Link => "Link",
            ShareMode::Copy => "Copy",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedFile {
    /// Relative to the root of the worktree, with `/` separators.
    pub path: String,
    #[serde(default)]
    pub mode: ShareMode,
}

/// Cleans up a path typed by the user, or explains why it can't be shared.
pub fn normalize(input: &str) -> Result<String> {
    let trimmed = input.trim().trim_end_matches(['/', '\\']);
    if trimmed.is_empty() {
        bail!("enter a path, such as .env");
    }
    let path = Path::new(trimmed);
    let mut parts = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) if !crate::paths::reserved(part) => {
                parts.push(part.to_string_lossy().into_owned())
            }
            Component::Normal(_) => bail!(".git and other reserved names can't be shared"),
            Component::CurDir => {}
            _ => bail!("use a path inside the project, such as .env or config/local.json"),
        }
    }
    if parts.is_empty() {
        bail!("enter a path, such as .env");
    }
    Ok(parts.join("/"))
}

/// What happened to one shared file in one worktree.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Linked,
    Copied,
    /// Symlinks weren't allowed (common on Windows), so it was copied.
    CopiedInstead,
    AlreadyThere,
    MissingInMain,
}

/// Updates the rules and populates worktrees from the current saved settings.
/// An exclusion update can't race past a copy that depends on its rules.
pub fn apply_configured(
    main: &Path,
    worktrees: &[PathBuf],
    config_path: &Path,
) -> Result<Vec<String>> {
    let common = git::common_dir(main)?.canonicalize()?;
    let _lock = exclude_lock(&common)?;
    let config = Config::load(config_path)?;
    let Some(project) = config.project(main) else {
        return Ok(Vec::new());
    };
    if project.shared_files.is_empty() || worktrees.is_empty() {
        return Ok(Vec::new());
    }
    write_exclude(main, &common, &project.shared_files)?;
    let mut notes: Vec<_> = worktrees
        .iter()
        .filter_map(|worktree| summarize(&apply(main, worktree, &project.shared_files)))
        .collect();
    notes.sort();
    notes.dedup();
    Ok(notes)
}

/// Gives `worktree` each shared file from `main` while holding the rules lock.
fn apply(main: &Path, worktree: &Path, files: &[SharedFile]) -> Vec<(String, Result<Outcome>)> {
    // Paths from `config.json` may have been edited by hand.
    let checked: Vec<(String, Result<String>)> = files
        .iter()
        .map(|file| (file.path.clone(), normalize(&file.path)))
        .collect();
    let wanted: Vec<PathBuf> = checked
        .iter()
        .filter_map(|(_, path)| path.as_ref().ok().map(PathBuf::from))
        .collect();
    let ignored = git::ignored(worktree, &wanted);
    files
        .iter()
        .zip(checked)
        .map(|(file, (shown, path))| {
            let result = path.and_then(|path| {
                let ignored = match &ignored {
                    Ok(ignored) => ignored.contains(Path::new(&path)),
                    Err(error) => bail!("couldn't ask Git what it ignores: {error:#}"),
                };
                apply_one(main, worktree, &path, file.mode, ignored)
            });
            (shown, result)
        })
        .collect()
}

fn apply_one(
    main: &Path,
    worktree: &Path,
    path: &str,
    mode: ShareMode,
    ignored: bool,
) -> Result<Outcome> {
    let source = crate::paths::worktree_entry(main, Path::new(path))?;
    let dest = crate::paths::worktree_entry(worktree, Path::new(path))?;
    if fs::symlink_metadata(&source).is_err() {
        return Ok(Outcome::MissingInMain);
    }
    if fs::symlink_metadata(&dest).is_ok() {
        return Ok(Outcome::AlreadyThere);
    }
    if !ignored {
        bail!(
            "Git doesn't ignore it in this worktree, so it wasn't shared: a .gitignore rule \
             overrides .git/info/exclude, or Git tracks it"
        );
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create {}", crate::paths::display(parent)))?;
    }
    let copied = |outcome| match copy::copy_new(&source, &dest, TopLink::Follow) {
        Ok(()) => Ok(outcome),
        // Made meanwhile, by someone else.
        Err(Failure::Taken) => Ok(Outcome::AlreadyThere),
        Err(Failure::Io(error)) => {
            Err(error).with_context(|| format!("could not copy {}", crate::paths::display(&source)))
        }
    };
    match mode {
        ShareMode::Copy => copied(Outcome::Copied),
        ShareMode::Link => match symlink(&source, &dest) {
            Ok(()) => Ok(Outcome::Linked),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                Ok(Outcome::AlreadyThere)
            }
            Err(error) if links_unsupported(&error) => copied(Outcome::CopiedInstead),
            Err(error) => Err(error)
                .with_context(|| format!("could not link {}", crate::paths::display(&dest))),
        },
    }
}

/// Whether making a symlink failed because they can't be made here, as on
/// Windows without Developer Mode or on a FAT disk.
fn links_unsupported(error: &std::io::Error) -> bool {
    // ERROR_PRIVILEGE_NOT_HELD
    const NO_PRIVILEGE: i32 = 1314;
    matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
    ) || (cfg!(windows) && error.raw_os_error() == Some(NO_PRIVILEGE))
}

#[cfg(unix)]
fn symlink(source: &Path, dest: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(source, dest)
}

#[cfg(windows)]
fn symlink(source: &Path, dest: &Path) -> std::io::Result<()> {
    if source.is_dir() {
        std::os::windows::fs::symlink_dir(source, dest)
    } else {
        std::os::windows::fs::symlink_file(source, dest)
    }
}

/// The links Heatblast made to `path` in `worktrees`: symlinks that point at
/// the main worktree's file. A copy, a real file someone put there, or a
/// link pointing anywhere else isn't one of them.
pub fn links_to(main: &Path, worktrees: &[PathBuf], path: &str) -> Vec<PathBuf> {
    let Ok(path) = normalize(path) else {
        return Vec::new();
    };
    let path = Path::new(&path);
    let Ok(target) = crate::paths::worktree_entry(main, path) else {
        return Vec::new();
    };
    worktrees
        .iter()
        .filter_map(|worktree| {
            let link = crate::paths::worktree_entry(worktree, path).ok()?;
            is_link_to(&link, &target).then(|| worktree.join(path))
        })
        .collect()
}

/// Removes links found by [`links_to`]. Each is checked again just before,
/// in case something replaced it since, so only a link is ever removed and
/// never what it points to.
pub fn remove_links(main: &Path, path: &str, links: &[PathBuf]) -> Vec<(PathBuf, Result<()>)> {
    links
        .iter()
        .map(|link| {
            let result = (|| -> Result<()> {
                let path = normalize(path)?;
                let relative = Path::new(&path);
                let root = link
                    .ancestors()
                    .nth(relative.components().count())
                    .context("the link has no worktree folder")?;
                let target = crate::paths::worktree_entry(main, relative)?;
                let resolved = crate::paths::worktree_entry(root, relative)?;
                anyhow::ensure!(
                    root.join(relative) == *link && is_link_to(&resolved, &target),
                    "{} is no longer a link to the main worktree, so it was kept",
                    crate::paths::display(link)
                );
                remove_link(&resolved)
                    .with_context(|| format!("could not remove {}", crate::paths::display(link)))
            })();
            (link.clone(), result)
        })
        .collect()
}

fn is_link_to(link: &Path, target: &Path) -> bool {
    let Ok(points_to) = fs::read_link(link) else {
        return false;
    };
    // The link holds the path it was made with. The main worktree may have
    // been reached another way since (`/var` is `/private/var` on a Mac), so
    // where both lead counts too.
    points_to == target
        || fs::canonicalize(link)
            .ok()
            .zip(fs::canonicalize(target).ok())
            .is_some_and(|(a, b)| a == b)
}

/// Removes a symlink itself. On Windows a link to a folder is removed like
/// a folder, which removes only the link; on Unix `remove_file` does both.
fn remove_link(link: &Path) -> std::io::Result<()> {
    match fs::remove_file(link) {
        Err(error) if cfg!(windows) => fs::remove_dir(link).map_err(|_| error),
        result => result,
    }
}

const BLOCK_START: &str = "# >>> heatblast shared files (managed by Heatblast)";
const BLOCK_END: &str = "# <<< heatblast shared files";

/// Reconciles `info/exclude` with settings saved by any running instance.
pub fn sync_exclude(repo: &Path, config_path: &Path) -> Result<()> {
    let common = git::common_dir(repo)?.canonicalize()?;
    let _lock = exclude_lock(&common)?;
    let config = Config::load(config_path)?;
    let files = config
        .project(repo)
        .map_or(&[][..], |project| project.shared_files.as_slice());
    write_exclude(repo, &common, files)
}

/// Rewrites Heatblast's rules, preserving any retired path a linked worktree
/// still has. Caller holds the repository's rules lock.
fn write_exclude(repo: &Path, common: &Path, files: &[SharedFile]) -> Result<()> {
    let path = common.join("info").join("exclude");
    let existing = read_exclude(&path)?;
    let mut listed: Vec<String> = files
        .iter()
        .filter_map(|file| normalize(&file.path).ok())
        .collect();
    let old_paths = block_entries(&existing);
    let worktrees = if old_paths.iter().any(|old| !listed.contains(old)) {
        git::list_worktrees(repo)?
    } else {
        Vec::new()
    };
    for old in old_paths {
        let still_there = worktrees
            .iter()
            .filter(|worktree| !worktree.is_main)
            .any(
                |worktree| match fs::symlink_metadata(worktree.path.join(&old)) {
                    Err(error) => error.kind() != std::io::ErrorKind::NotFound,
                    Ok(_) => true,
                },
            );
        if still_there && !listed.contains(&old) {
            listed.push(old);
        }
    }
    let updated = replace_block(&existing, &listed);
    if updated != existing {
        save_exclude(&path, &updated)?;
    }
    Ok(())
}

const STAGING_NOTE: &str =
    "# Heatblast's temporary folders, when they can't go in the Git folder (managed by Heatblast)";

/// Makes Git ignore Heatblast's temporary folders (`.heatblast-save-…` and
/// the like) wherever they are in `repo`'s worktrees: for staging beside a
/// file, as when the Git folder is on another volume. Rules already there
/// are left as they are.
pub fn ignore_staging(repo: &Path) -> Result<()> {
    let common = git::common_dir(repo)?.canonicalize()?;
    let _lock = exclude_lock(&common)?;
    let path = common.join("info").join("exclude");
    let existing = read_exclude(&path)?;
    let missing: Vec<String> = git::Staging::ALL
        .iter()
        // Only folders, at any depth.
        .map(|kind| format!("{}*/", kind.prefix()))
        .filter(|rule| !existing.lines().any(|line| line == rule))
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    let mut updated = existing.clone();
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push('\n');
    }
    if !existing.lines().any(|line| line == STAGING_NOTE) {
        if !updated.is_empty() {
            updated.push('\n');
        }
        updated.push_str(STAGING_NOTE);
        updated.push('\n');
    }
    for rule in missing {
        updated.push_str(&rule);
        updated.push('\n');
    }
    save_exclude(&path, &updated)
}

fn read_exclude(path: &Path) -> Result<String> {
    match fs::read(path) {
        Ok(bytes) => String::from_utf8(bytes)
            .ok()
            .with_context(|| format!("{} isn't text", crate::paths::display(path))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(String::new()),
        // Unreadable now: writing would lose the user's own rules.
        Err(error) => {
            Err(error).with_context(|| format!("could not read {}", crate::paths::display(path)))
        }
    }
}

fn save_exclude(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    safe_write::write(path, text.as_bytes(), None)
}

fn exclude_lock(git_dir: &Path) -> Result<fs::File> {
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(git_dir.join("heatblast-exclude.lock"))
        .context("couldn't open the lock for .git/info/exclude")?;
    lock.lock().context("couldn't lock .git/info/exclude")?;
    Ok(lock)
}

/// The file without Heatblast's section, and the paths that section lists.
/// A start with no end after it was cut short, so what follows it is the
/// user's own.
fn split_block(existing: &str) -> (Vec<&str>, Vec<&str>) {
    let lines: Vec<&str> = existing.lines().collect();
    let (mut kept, mut entries) = (Vec::new(), Vec::new());
    let mut ix = 0;
    while ix < lines.len() {
        let line = lines[ix];
        ix += 1;
        if line == BLOCK_START {
            if let Some(len) = lines[ix..].iter().position(|l| *l == BLOCK_END) {
                entries.extend(&lines[ix..ix + len]);
                ix += len + 1;
            }
        } else if line != BLOCK_END {
            kept.push(line);
        }
    }
    (kept, entries)
}

/// The paths Heatblast's section of `existing` lists.
fn block_entries(existing: &str) -> Vec<String> {
    split_block(existing)
        .1
        .into_iter()
        .filter_map(|line| line.strip_prefix('/'))
        .map(unescape_pattern)
        .collect()
}

fn replace_block(existing: &str, paths: &[String]) -> String {
    let (mut kept, _) = split_block(existing);
    while kept.last().is_some_and(|line| line.trim().is_empty()) {
        kept.pop();
    }
    let mut out = kept.join("\n");
    if !paths.is_empty() {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(BLOCK_START);
        out.push('\n');
        for path in paths {
            // Leading `/` anchors to the root; no trailing `/`, so a symlink
            // to a folder matches too.
            out.push('/');
            out.push_str(&escape_pattern(path));
            out.push('\n');
        }
        out.push_str(BLOCK_END);
    }
    if !out.is_empty() {
        out.push('\n');
    }
    out
}

fn unescape_pattern(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

fn escape_pattern(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for c in path.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Turns the results of [`apply`] into a short note for the user, or `None`
/// when everything went as expected.
pub fn summarize(results: &[(String, Result<Outcome>)]) -> Option<String> {
    let mut notes = Vec::new();
    for (path, result) in results {
        match result {
            Ok(Outcome::MissingInMain) => notes.push(format!("{path} isn't in the main worktree")),
            Ok(Outcome::CopiedInstead) => notes.push(format!(
                "{path} was copied, because symlinks aren't allowed here"
            )),
            Err(error) => notes.push(format!("{path}: {error}")),
            Ok(_) => {}
        }
    }
    (!notes.is_empty()).then(|| notes.join("; "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::tests::{git, repo};

    fn shared(path: &str, mode: ShareMode) -> SharedFile {
        SharedFile {
            path: path.into(),
            mode,
        }
    }

    #[test]
    fn normalizes_paths() {
        assert_eq!(
            normalize(" ./config/local.json ").unwrap(),
            "config/local.json"
        );
        assert_eq!(normalize("node_modules/").unwrap(), "node_modules");
        assert!(normalize("../secrets").is_err());
        assert!(normalize("/etc/passwd").is_err());
        assert!(normalize(".git/config").is_err());
        assert!(normalize("  ").is_err());
    }

    #[test]
    fn exclude_block_is_replaced_not_duplicated() {
        let before = "# user rule\n*.log\n";
        let once = replace_block(before, &[".env".into()]);
        let twice = replace_block(&once, &["node_modules".into()]);
        assert!(twice.starts_with("# user rule\n*.log\n\n"));
        assert!(twice.contains("/node_modules\n"));
        assert!(!twice.contains("/.env"));
        assert_eq!(twice.matches(BLOCK_START).count(), 1);
        assert_eq!(replace_block(&twice, &[]), before);
        assert_eq!(escape_pattern("a[1]*.txt"), "a\\[1\\]\\*.txt");
        assert_eq!(unescape_pattern(&escape_pattern("a[1]*.txt")), "a[1]*.txt");
        assert_eq!(
            block_entries(&replace_block(before, &["a[1]".into()])),
            ["a[1]"]
        );

        // A section cut short keeps the user's rules after it.
        let cut = format!("{BLOCK_START}\n/.env\n# mine\n*.tmp\n");
        let fixed = replace_block(&cut, &[".env".into()]);
        assert!(fixed.contains("# mine\n*.tmp\n"), "{fixed}");
        assert_eq!(fixed.matches(BLOCK_START).count(), 1);
        assert_eq!(block_entries(&fixed), [".env"]);
    }

    #[test]
    fn exclude_updates_read_current_settings_and_keep_the_users_rules() {
        let (dir, repo) = repo();
        let exclude = git::common_dir(&repo).unwrap().join("info/exclude");
        fs::write(
            &exclude,
            replace_block("# user rule\n*.log\n", &["old".into()]),
        )
        .unwrap();
        let config_path = dir.path().join("config.json");
        let mut project = crate::config::ProjectConfig::new(repo.clone());
        project.shared_files = vec![shared(".env", ShareMode::Link)];
        let config = Config {
            projects: vec![project],
            ..Config::default()
        };
        config
            .save_merged(&Config::default(), &config_path)
            .unwrap();
        sync_exclude(&repo, &config_path).unwrap();
        let text = fs::read_to_string(&exclude).unwrap();
        assert!(text.contains("/.env\n") && !text.contains("/old"), "{text}");
        assert!(text.contains("# user rule\n*.log\n"), "{text}");

        // An exclude file that can't be read is never replaced.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&exclude, fs::Permissions::from_mode(0o000)).unwrap();
            if fs::read(&exclude).is_err() {
                assert!(sync_exclude(&repo, &config_path).is_err());
            }
            fs::set_permissions(&exclude, fs::Permissions::from_mode(0o644)).unwrap();
            assert_eq!(fs::read_to_string(&exclude).unwrap(), text);
        }
    }

    fn update_exclude(repo: &Path, files: &[SharedFile]) -> Result<()> {
        let common = git::common_dir(repo)?;
        let _lock = exclude_lock(&common)?;
        write_exclude(repo, &common, files)
    }

    #[test]
    fn an_unshared_copy_stays_out_of_git() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        let files = [shared(".env", ShareMode::Copy)];
        update_exclude(&repo, &files).unwrap();
        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        apply(&repo, &worktree, &files);
        assert!(worktree.join(".env").exists());

        // No longer shared, but the copy is still there: still excluded.
        update_exclude(&repo, &[]).unwrap();
        assert!(git::untracked_files(&worktree).unwrap().is_empty());
        // Once it's gone, so is the rule.
        fs::remove_file(worktree.join(".env")).unwrap();
        update_exclude(&repo, &[]).unwrap();
        let exclude = git::common_dir(&repo).unwrap().join("info/exclude");
        assert!(
            !fs::read_to_string(&exclude)
                .unwrap_or_default()
                .contains(".env")
        );
    }

    #[test]
    fn nothing_is_shared_that_git_would_not_ignore() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::write(repo.join("local.json"), "{}").unwrap();
        let files = [
            shared(".env", ShareMode::Link),
            shared("local.json", ShareMode::Copy),
            // Hand-edited into config.json.
            shared("../outside", ShareMode::Copy),
        ];
        update_exclude(&repo, &files).unwrap();
        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        // The worktree un-ignores `.env` with a rule of its own.
        fs::write(worktree.join(".gitignore"), "!.env\n").unwrap();
        let results = apply(&repo, &worktree, &files);
        assert!(format!("{:#}", results[0].1.as_ref().unwrap_err()).contains("doesn't ignore"));
        assert!(fs::symlink_metadata(worktree.join(".env")).is_err());
        assert_eq!(results[1].1.as_ref().unwrap(), &Outcome::Copied);
        assert!(results[2].1.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_original_is_copied_as_a_file() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env.development"), "PORT=1\n").unwrap();
        std::os::unix::fs::symlink(".env.development", repo.join(".env")).unwrap();
        let files = [shared(".env", ShareMode::Copy)];
        update_exclude(&repo, &files).unwrap();
        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        apply(&repo, &worktree, &files);
        let copy = worktree.join(".env");
        assert!(
            !fs::symlink_metadata(&copy)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&copy).unwrap(), "PORT=1\n");
    }

    #[test]
    fn links_and_copies_into_a_worktree_and_keeps_them_out_of_git() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("node_modules/pkg/index.js"), "x").unwrap();
        fs::write(repo.join("local.json"), "{}").unwrap();

        let files = vec![
            shared(".env", ShareMode::Link),
            shared("node_modules", ShareMode::Link),
            shared("local.json", ShareMode::Copy),
            shared("missing.txt", ShareMode::Link),
        ];
        update_exclude(&repo, &files).unwrap();

        let worktree = git::tests::worktree_path(&repo, "feat");
        git::add_worktree(&repo, &worktree, "feat", Some("main")).unwrap();
        let results = apply(&repo, &worktree, &files);
        let outcomes: Vec<_> = results.iter().map(|(_, r)| r.as_ref().unwrap()).collect();
        if cfg!(unix) {
            assert_eq!(outcomes[0], &Outcome::Linked);
            assert_eq!(outcomes[1], &Outcome::Linked);
        }
        assert_eq!(outcomes[2], &Outcome::Copied);
        assert_eq!(outcomes[3], &Outcome::MissingInMain);
        assert!(summarize(&results).unwrap().contains("missing.txt"));

        assert_eq!(
            fs::read_to_string(worktree.join(".env")).unwrap(),
            "SECRET=1\n"
        );
        // Nothing shared shows up as a change, so `git add .` won't take it.
        assert_eq!(
            git::untracked_files(&worktree).unwrap(),
            Vec::<PathBuf>::new()
        );

        // Running again changes nothing.
        let again = apply(&repo, &worktree, &files);
        assert!(
            again
                .iter()
                .take(3)
                .all(|(_, r)| matches!(r, Ok(Outcome::AlreadyThere)))
        );

        // Removing the worktree deletes the links, never what they point to.
        git::remove_worktree(&repo, &worktree, false).unwrap();
        assert!(repo.join(".env").exists());
        assert!(repo.join("node_modules/pkg/index.js").exists());
        git(&repo, &["status"]);
    }

    #[cfg(unix)]
    #[test]
    fn only_links_back_to_the_main_worktree_are_removed() {
        let (_dir, repo) = repo();
        fs::write(repo.join(".env"), "SECRET=1\n").unwrap();
        fs::create_dir_all(repo.join("node_modules/pkg")).unwrap();
        fs::write(repo.join("elsewhere"), "x").unwrap();
        let everything = [
            shared(".env", ShareMode::Link),
            shared("node_modules", ShareMode::Link),
        ];
        update_exclude(&repo, &everything).unwrap();

        let make = |name: &str| {
            let worktree = git::tests::worktree_path(&repo, name);
            git::add_worktree(&repo, &worktree, name, Some("main")).unwrap();
            worktree
        };
        let (linked, copied, own, other) = (make("a"), make("b"), make("c"), make("d"));
        let link = |worktree: &Path, path: &str| {
            apply(&repo, worktree, &[shared(path, ShareMode::Link)]);
        };
        link(&linked, ".env");
        link(&linked, "node_modules");
        apply(&repo, &copied, &[shared(".env", ShareMode::Copy)]);
        fs::write(own.join(".env"), "MINE=1\n").unwrap();
        std::os::unix::fs::symlink(repo.join("elsewhere"), other.join(".env")).unwrap();

        let worktrees = vec![linked.clone(), copied.clone(), own.clone(), other.clone()];
        let found = links_to(&repo, &worktrees, ".env");
        assert_eq!(found, vec![linked.join(".env")]);

        // Something replaced the link since: it's kept.
        let stale = links_to(&repo, &worktrees, "node_modules");
        fs::remove_file(linked.join("node_modules")).unwrap();
        fs::create_dir(linked.join("node_modules")).unwrap();
        let results = remove_links(&repo, "node_modules", &stale);
        assert!(results[0].1.is_err());
        assert!(linked.join("node_modules").is_dir());

        let results = remove_links(&repo, ".env", &found);
        assert!(results.iter().all(|(_, r)| r.is_ok()));
        assert!(fs::symlink_metadata(linked.join(".env")).is_err());
        // The original and everything that wasn't a link to it are intact.
        assert_eq!(fs::read_to_string(repo.join(".env")).unwrap(), "SECRET=1\n");
        assert_eq!(
            fs::read_to_string(copied.join(".env")).unwrap(),
            "SECRET=1\n"
        );
        assert_eq!(fs::read_to_string(own.join(".env")).unwrap(), "MINE=1\n");
        assert!(fs::read_link(other.join(".env")).is_ok());
    }
}
