//! The CHANGES panel's tree: the changed files under their folders, as Zed
//! and VS Code show them. A folder that holds nothing but one folder shares
//! its row, `src/components/forms`, so deep paths don't cost a row each.
//!
//! The files are sorted once, into the order the tree shows them (`sort`),
//! and the diff follows that order too, so scrolling the review matches the
//! tree. Folders start open; the panel remembers the ones closed.

use std::collections::HashSet;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::diff::FileDiff;
use crate::file_tree::SortKey;

/// One row of the tree, depth first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChangeRow {
    Folder {
        /// The folder's path from the worktree, its id for opening and closing.
        path: PathBuf,
        /// What the row says: one folder, or a chain of them, `src/ui`.
        label: String,
        depth: usize,
        expanded: bool,
    },
    File {
        /// Where the file is in the diff's list.
        file: usize,
        depth: usize,
    },
}

/// Sorts changed files into the tree's order: at each level folders come
/// before files, and names compare as the FILES tree compares them.
pub fn sort(files: &mut [FileDiff]) {
    // Each path as the keys of its parts, compared part by part.
    files.sort_by_cached_key(|file| {
        let parts: Vec<&OsStr> = file.path.iter().collect();
        let last = parts.len().saturating_sub(1);
        parts
            .iter()
            .enumerate()
            .map(|(i, part)| SortKey::new(i < last, &part.to_string_lossy()))
            .collect::<Vec<_>>()
    });
}

#[derive(Default)]
struct Node<'a> {
    folders: Vec<(&'a OsStr, Node<'a>)>,
    files: Vec<usize>,
}

/// The rows for `files`, which [`sort`] has put in order, with the folders
/// in `collapsed` closed.
pub fn rows(files: &[FileDiff], collapsed: &HashSet<PathBuf>) -> Vec<ChangeRow> {
    let mut root = Node::default();
    for (ix, file) in files.iter().enumerate() {
        let mut node = &mut root;
        let mut parts = file.path.iter().peekable();
        while let Some(part) = parts.next() {
            if parts.peek().is_none() {
                node.files.push(ix);
                break;
            }
            // Sorted, so a folder's files arrive together: it's the last one.
            if node.folders.last().is_none_or(|(name, _)| *name != part) {
                node.folders.push((part, Node::default()));
            }
            node = &mut node.folders.last_mut().expect("just pushed").1;
        }
    }
    let mut rows = Vec::new();
    emit(&root, Path::new(""), 0, collapsed, &mut rows);
    rows
}

fn emit(
    node: &Node,
    prefix: &Path,
    depth: usize,
    collapsed: &HashSet<PathBuf>,
    rows: &mut Vec<ChangeRow>,
) {
    for (name, child) in &node.folders {
        let mut path = prefix.join(name);
        let mut label = name.to_string_lossy().into_owned();
        let mut child = child;
        while child.files.is_empty()
            && let [(name, only)] = child.folders.as_slice()
        {
            path = path.join(name);
            label = format!("{label}/{}", name.to_string_lossy());
            child = only;
        }
        let expanded = !collapsed.contains(&path);
        rows.push(ChangeRow::Folder {
            path: path.clone(),
            label,
            depth,
            expanded,
        });
        if expanded {
            emit(child, &path, depth + 1, collapsed, rows);
        }
    }
    rows.extend(
        node.files
            .iter()
            .map(|&file| ChangeRow::File { file, depth }),
    );
}

/// The folders to open so `path` has a row: each folder above it, outermost
/// first.
pub fn ancestors(path: &Path) -> impl Iterator<Item = &Path> {
    crate::watch::ancestors(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn files(paths: &[&str]) -> Vec<FileDiff> {
        let mut files: Vec<FileDiff> = paths.iter().map(|p| FileDiff::named(p)).collect();
        sort(&mut files);
        files
    }

    /// The tree as text: two spaces a level, folders ending in `/`, closed
    /// ones in brackets.
    fn outline(files: &[FileDiff], collapsed: &[&str]) -> Vec<String> {
        let collapsed = collapsed.iter().map(PathBuf::from).collect();
        rows(files, &collapsed)
            .into_iter()
            .map(|row| match row {
                ChangeRow::Folder {
                    label,
                    depth,
                    expanded,
                    ..
                } => {
                    let label = if expanded {
                        format!("{label}/")
                    } else {
                        format!("[{label}/]")
                    };
                    format!("{}{label}", "  ".repeat(depth))
                }
                ChangeRow::File { file, depth } => {
                    let name = files[file].name();
                    format!("{}{name}", "  ".repeat(depth))
                }
            })
            .collect()
    }

    #[test]
    fn folders_come_first_and_lone_folders_share_a_row() {
        let files = files(&[
            "README.md",
            "src/main.rs",
            "src/ui/forms/field.rs",
            "src/ui/forms/form.rs",
            "src/lib.rs",
            "docs/guide/intro.md",
            "src/ui/button.rs",
            "src/file10.rs",
            "src/file9.rs",
        ]);
        assert_eq!(
            outline(&files, &[]),
            [
                "docs/guide/",
                "  intro.md",
                "src/",
                "  ui/",
                "    forms/",
                "      field.rs",
                "      form.rs",
                "    button.rs",
                "  file9.rs",
                "  file10.rs",
                "  lib.rs",
                "  main.rs",
                "README.md",
            ]
        );
        // The diff follows the same order.
        assert_eq!(files[0].path, Path::new("docs/guide/intro.md"));
        assert_eq!(files.last().unwrap().path, Path::new("README.md"));
    }

    #[test]
    fn closed_folders_hide_what_they_hold() {
        let files = files(&["src/ui/a.rs", "src/b.rs", "c.rs"]);
        assert_eq!(
            outline(&files, &["src/ui"]),
            ["src/", "  [ui/]", "  b.rs", "c.rs"]
        );
        assert_eq!(outline(&files, &["src"]), ["[src/]", "c.rs"]);
        assert_eq!(
            ancestors(Path::new("src/ui/a.rs")).collect::<Vec<_>>(),
            [Path::new("src"), Path::new("src/ui")]
        );
    }

    #[test]
    fn a_file_and_a_folder_of_the_same_name_both_show() {
        // A file replaced by a folder of the same name, in one change.
        let files = files(&["thing/inner.rs", "thing"]);
        assert_eq!(outline(&files, &[]), ["thing/", "  inner.rs", "thing"]);
    }
}
