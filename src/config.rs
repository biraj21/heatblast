//! What Heatblast remembers between launches: the projects you added and
//! their settings. Worktrees aren't saved, since Git is the source of truth.
//!
//! Two copies of Heatblast may run at once, such as an installed one and one
//! being built. Rather than allow only one, which needs a way to hand off
//! to the running copy, each save rereads the file under a lock and merges:
//! what this copy changed since it last read the file wins, and everything
//! else is kept as the other copy left it.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::shared_files::SharedFile;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// The file's shape. Files from before this field have the same shape
    /// as version 1, and read as 0.
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub projects: Vec<ProjectConfig>,
    #[serde(default)]
    pub layout: Layout,
}

/// The window's sidebars: projects on the left; changes or files on the
/// right.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub left: Sidebar,
    pub right: Sidebar,
    /// What the right sidebar shows. A field added later, so files without
    /// it get the default.
    #[serde(default)]
    pub panel: Panel,
}

impl Default for Layout {
    fn default() -> Self {
        Self {
            left: Sidebar {
                open: true,
                width: 264.,
            },
            right: Sidebar {
                open: true,
                width: 280.,
            },
            panel: Panel::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Panel {
    /// The worktree's folders; each file opens in an editor.
    #[default]
    Files,
    /// The files changed since the base branch; each opens the diff.
    Changes,
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Sidebar {
    pub open: bool,
    pub width: f32,
}

impl Sidebar {
    pub const MIN_WIDTH: f32 = 180.;
    pub const MAX_WIDTH: f32 = 600.;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// The main worktree, which identifies the project.
    pub path: PathBuf,
    #[serde(default)]
    pub shared_files: Vec<SharedFile>,
    /// Overrides the detected base branch, such as `origin/develop`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_branch: Option<String>,
}

impl ProjectConfig {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            shared_files: Vec::new(),
            base_branch: None,
        }
    }
}

/// The version this Heatblast writes. It goes up only when an older
/// Heatblast would misread the file, such as a field changing meaning. A new
/// field with a default, like `layout.panel`, doesn't need it: an older copy
/// ignores it, and at worst puts it back to the default when it saves.
pub const VERSION: u32 = 1;

impl Config {
    /// Whether a newer Heatblast wrote this. Saving it would drop what that
    /// version added, so it isn't saved.
    pub fn is_newer(&self) -> bool {
        self.version > VERSION
    }

    /// `~/Library/Application Support/heatblast/config.json` on macOS,
    /// `~/.config/heatblast/config.json` on Linux, `%APPDATA%` on Windows.
    /// `HEATBLAST_CONFIG` overrides it, which keeps experiments away from
    /// your real projects.
    pub fn default_path() -> PathBuf {
        if let Some(path) = std::env::var_os("HEATBLAST_CONFIG") {
            return PathBuf::from(path);
        }
        dirs::config_dir()
            .unwrap_or_else(std::env::temp_dir)
            .join("heatblast")
            .join("config.json")
    }

    /// A missing file is an empty config. A broken one is an error, so it
    /// is never silently overwritten.
    pub fn load(path: &Path) -> Result<Self> {
        match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).with_context(|| {
                format!(
                    "{} isn't valid. Fix or delete it.",
                    crate::paths::display(path)
                )
            }),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error)
                .with_context(|| format!("could not read {}", crate::paths::display(path))),
        }
    }

    /// Saves what changed since `base`, the config as last read or saved,
    /// into whatever another copy of Heatblast has saved meanwhile. Returns
    /// the merged config, now on disk.
    pub fn save_merged(&self, base: &Config, path: &Path) -> Result<Config> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Held until the merged file is in place, so two copies saving at
        // once take turns.
        let lock = fs::File::create(path.with_extension("json.lock"))?;
        lock.lock()?;
        let theirs = Config::load(path)?;
        if theirs.is_newer() {
            anyhow::bail!(
                "{} was saved by a newer Heatblast, so settings aren't saved",
                crate::paths::display(path)
            );
        }
        let merged = merge(base, self, &theirs);
        merged.write(path)?;
        Ok(merged)
    }

    /// Writes to a temporary file, then renames it into place, so a crash
    /// mid-write can't leave a half-written config.
    fn write(&self, path: &Path) -> Result<()> {
        let temp = path.with_extension("json.tmp");
        fs::write(&temp, serde_json::to_string_pretty(self)? + "\n")?;
        fs::rename(&temp, path)
            .with_context(|| format!("could not save {}", crate::paths::display(path)))?;
        Ok(())
    }

    pub fn project(&self, path: &Path) -> Option<&ProjectConfig> {
        self.projects.iter().find(|p| p.path == path)
    }

    pub fn project_mut(&mut self, path: &Path) -> Option<&mut ProjectConfig> {
        self.projects.iter_mut().find(|p| p.path == path)
    }
}

/// A three-way merge: `ours` and `theirs` both started from `base`. Each
/// project is merged whole, and ours wins where both changed it.
fn merge(base: &Config, ours: &Config, theirs: &Config) -> Config {
    let mut projects = theirs.projects.clone();
    let find = |list: &[ProjectConfig], path: &Path| list.iter().position(|p| p.path == path);
    for project in &base.projects {
        if find(&ours.projects, &project.path).is_none() {
            projects.retain(|p| p.path != project.path);
        }
    }
    for project in &ours.projects {
        let before = base.projects.iter().find(|p| p.path == project.path);
        if before == Some(project) {
            continue;
        }
        match find(&projects, &project.path) {
            Some(ix) => projects[ix] = project.clone(),
            None => projects.push(project.clone()),
        }
    }
    Config {
        version: VERSION,
        projects,
        layout: if ours.layout != base.layout {
            ours.layout
        } else {
            theirs.layout
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared_files::ShareMode;

    #[test]
    fn round_trips_and_tolerates_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        assert_eq!(Config::load(&path).unwrap(), Config::default());

        let mut config = Config::default();
        let mut project = ProjectConfig::new("/src/app".into());
        project.shared_files.push(SharedFile {
            path: ".env".into(),
            mode: ShareMode::Copy,
        });
        config.projects.push(project);
        let saved = config.save_merged(&Config::default(), &path).unwrap();
        config.version = VERSION;
        assert_eq!(saved, config);
        assert_eq!(Config::load(&path).unwrap(), config);

        fs::write(
            &path,
            r#"{"projects":[{"path":"/x","shared_files":[{"path":".env"}]}]}"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        assert_eq!(loaded.projects[0].shared_files[0].mode, ShareMode::Link);

        // Older files have no version, and read as version 0.
        assert_eq!(loaded.version, 0);
        assert!(!loaded.is_newer());

        fs::write(&path, "not json").unwrap();
        assert!(Config::load(&path).is_err());
        // A broken file is never saved over.
        assert!(config.save_merged(&Config::default(), &path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn two_copies_keep_each_other_s_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut start = Config::default();
        start.projects.push(ProjectConfig::new("/shared".into()));
        start.projects.push(ProjectConfig::new("/old".into()));
        let start = start.save_merged(&Config::default(), &path).unwrap();

        // Both copies read the same file.
        let (base_a, mut a) = (start.clone(), start.clone());
        let (base_b, mut b) = (start.clone(), start.clone());

        // A adds a project and moves the sidebar; B removes one and sets a
        // base branch on the shared one.
        a.projects.push(ProjectConfig::new("/from-a".into()));
        a.layout.left.width = 300.;
        a.save_merged(&base_a, &path).unwrap();
        b.projects.retain(|p| p.path != Path::new("/old"));
        b.project_mut(Path::new("/shared")).unwrap().base_branch = Some("develop".into());
        let merged = b.save_merged(&base_b, &path).unwrap();

        let paths: Vec<_> = merged.projects.iter().map(|p| p.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/shared"), PathBuf::from("/from-a")]);
        assert_eq!(merged.projects[0].base_branch.as_deref(), Some("develop"));
        assert_eq!(merged.layout.left.width, 300.);
        assert_eq!(Config::load(&path).unwrap(), merged);
    }

    #[test]
    fn a_newer_file_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let newer = r#"{"version": 99, "projects": [{"path": "/x"}], "something_new": true}"#;
        fs::write(&path, newer).unwrap();
        let config = Config::load(&path).unwrap();
        assert!(config.is_newer());
        assert_eq!(config.projects.len(), 1);
        assert!(config.save_merged(&config, &path).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    }
}
