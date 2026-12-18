//! How the app shows a path to people. Every label and message that names a
//! path goes through [`display`], so they all read the same way and a change
//! here changes them all.

use std::ffi::OsStr;
use std::fs;
use std::path::{Component, MAIN_SEPARATOR, Path, PathBuf};

use anyhow::{Context as _, Result, ensure};

pub fn reserved(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        let name = if cfg!(windows) {
            name.trim_end_matches([' ', '.'])
        } else {
            name
        };
        name.eq_ignore_ascii_case(".git") || (cfg!(windows) && name.contains(':'))
    })
}

/// Resolves a mutation's parent without following the final entry. A link
/// can itself be moved or removed, but a linked parent must stay in the
/// worktree and away from Git's metadata.
pub fn worktree_entry(root: &Path, path: &Path) -> Result<PathBuf> {
    let name = path
        .file_name()
        .context("choose an entry inside the worktree")?;
    ensure!(!reserved(name), "that name is reserved");
    let entry = worktree_folder(root, path.parent().unwrap_or(Path::new("")))?.join(name);
    #[cfg(windows)]
    if fs::symlink_metadata(&entry).is_ok_and(|info| !info.is_symlink()) {
        let resolved = entry.canonicalize()?;
        ensure!(
            !resolved.file_name().is_some_and(reserved),
            "that name is reserved"
        );
    }
    Ok(entry)
}

/// Resolves the existing directory prefix, keeping any missing tail for a
/// create operation. Callers use this path for the mutation itself.
pub fn worktree_folder(root: &Path, relative: &Path) -> Result<PathBuf> {
    let root = root.canonicalize()?;
    let mut folder = root.clone();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            anyhow::bail!("keep the path inside the worktree");
        };
        ensure!(!reserved(name), "that folder name is reserved");
        folder.push(name);
        match fs::symlink_metadata(&folder) {
            Ok(info) if info.is_dir() && !cfg!(windows) => {}
            Ok(info) if info.is_dir() || info.is_symlink() => {
                let resolved = folder.canonicalize()?;
                let inside = resolved
                    .strip_prefix(&root)
                    .context("a folder link points outside the worktree")?;
                ensure!(
                    !inside.components().any(|part| reserved(part.as_os_str())),
                    "a folder link points into Git's metadata"
                );
                ensure!(resolved.is_dir(), "{} is not a folder", display(&folder));
                folder = resolved;
            }
            Ok(info) if info.is_file() => anyhow::bail!(
                "{} is a file, so nothing can go inside it",
                display(&folder)
            ),
            Ok(_) => anyhow::bail!("{} is not a folder", display(&folder)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(folder)
}

/// A path in full, with the home folder as `~` where shells write it that
/// way (not on Windows): `~/heatblast/workspaces/app/feat`. A path that has to work
/// somewhere else, such as one put on the clipboard, uses the real path.
pub fn display(path: &Path) -> String {
    display_from(path, dirs::home_dir().as_deref())
}

#[expect(clippy::disallowed_methods, reason = "the one place that may")]
fn display_from(path: &Path, home: Option<&Path>) -> String {
    if cfg!(unix)
        && let Some(rest) = home.and_then(|home| path.strip_prefix(home).ok())
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~{MAIN_SEPARATOR}{}", rest.display())
        };
    }
    path.display().to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn writes_home_as_a_tilde() {
        let home = Some(Path::new("/Users/me"));
        let show = |path: &str| display_from(Path::new(path), home);
        assert_eq!(
            show("/Users/me/heatblast/workspaces/app/feat"),
            "~/heatblast/workspaces/app/feat"
        );
        assert_eq!(show("/Users/me"), "~");
        // Only whole folder names count: /Users/mel isn't inside /Users/me.
        assert_eq!(show("/Users/mel/app"), "/Users/mel/app");
        assert_eq!(show("/tmp/app"), "/tmp/app");
        assert_eq!(
            display_from(Path::new("/Users/me/app"), None),
            "/Users/me/app"
        );
    }
}
