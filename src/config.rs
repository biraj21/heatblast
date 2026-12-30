//! What Heatblast remembers between launches: the projects you added and
//! their settings. Worktrees aren't saved, since Git is the source of truth.
//!
//! Two copies of Heatblast may run at once, such as an installed one and one
//! being built. Rather than allow only one, which needs a way to hand off
//! to the running copy, each save rereads the file under a lock and merges:
//! what this copy changed since it last read the file wins, and everything
//! else is kept as the other copy left it.

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use serde::{Deserialize, Serialize};

use crate::shared_files::SharedFile;
use crate::theme::{MonoFont, Theme};

/// Settings this copy doesn't know, written by a newer one (or one built
/// from a branch), kept as they were so saving doesn't erase them: serde
/// skips unknown fields when reading, and a save writes the whole file.
pub type Extra = serde_json::Map<String, serde_json::Value>;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(from = "ConfigFile", into = "ConfigFile")]
pub struct Config {
    /// The file's shape. Files from before this field have the same shape
    /// as version 1, and read as 0.
    pub version: u32,
    pub projects: Vec<ProjectConfig>,
    /// Folders that aren't repositories, added for their terminals.
    pub folders: Vec<FolderConfig>,
    pub layout: Layout,
    pub theme: Theme,
    /// The font of terminals, the editor and diffs.
    pub font: MonoFont,
    /// Unknown settings at the top level.
    pub extra: Extra,
    /// Unknown settings in `layout`, kept here so [`Layout`] stays `Copy`.
    pub layout_extra: Extra,
}

/// [`Config`] as it's written in the file.
#[derive(Serialize, Deserialize)]
struct ConfigFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    projects: Vec<ProjectConfig>,
    /// Apart from the projects, so a Heatblast from before it leaves these
    /// alone instead of taking them for repositories.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<FolderConfig>,
    #[serde(default)]
    layout: LayoutFile,
    #[serde(
        default,
        deserialize_with = "known",
        skip_serializing_if = "is_default"
    )]
    theme: Theme,
    #[serde(
        default,
        deserialize_with = "known",
        skip_serializing_if = "is_default"
    )]
    font: MonoFont,
    #[serde(flatten)]
    extra: Extra,
}

fn is_default<T: Default + PartialEq>(value: &T) -> bool {
    *value == T::default()
}

#[derive(Default, Serialize, Deserialize)]
struct LayoutFile {
    #[serde(flatten)]
    layout: Layout,
    #[serde(flatten)]
    extra: Extra,
}

impl From<ConfigFile> for Config {
    fn from(file: ConfigFile) -> Self {
        Self {
            version: file.version,
            projects: file.projects,
            folders: file.folders,
            layout: file.layout.layout,
            theme: file.theme,
            font: file.font,
            extra: file.extra,
            layout_extra: file.layout.extra,
        }
    }
}

impl From<Config> for ConfigFile {
    fn from(config: Config) -> Self {
        Self {
            version: config.version,
            projects: config.projects,
            folders: config.folders,
            layout: LayoutFile {
                layout: config.layout,
                extra: config.layout_extra,
            },
            theme: config.theme,
            font: config.font,
            extra: config.extra,
        }
    }
}

/// The window's sidebars: projects on the left; files, changes or history
/// on the right.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Layout {
    pub left: Sidebar,
    pub right: Sidebar,
    /// What the right sidebar shows. A field added later, so files without
    /// it get the default, and so does a panel only a newer copy knows.
    #[serde(default, deserialize_with = "known")]
    pub panel: Panel,
    /// Whether the left sidebar lists only the starred worktrees.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starred: bool,
    /// Whether a worktree's tabs are listed in the left sidebar, instead of
    /// across the top.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_tabs: bool,
}

/// A panel, theme or font this copy doesn't know, saved by a newer one, is
/// the default instead of making the whole file unreadable.
fn known<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl Layout {
    /// Whether the tabs are in the left sidebar now. While that's hidden
    /// they're across the top.
    pub fn tabs_in_sidebar(&self) -> bool {
        self.side_tabs && self.left.open
    }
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
            starred: false,
            side_tabs: false,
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
    /// The worktree's commits, newest first, a page at a time.
    History,
    /// Find in Files: text looked for in the worktree's files.
    Search,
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
    /// Folded in the sidebar, so it opens the way it was left.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    /// Its GitHub owner when last read, so the sidebar opens with it in its
    /// group instead of moving it there a moment later.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Its starred worktrees, by path.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub starred: BTreeSet<PathBuf>,
    #[serde(flatten)]
    pub extra: Extra,
}

impl ProjectConfig {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            shared_files: Vec::new(),
            base_branch: None,
            collapsed: false,
            owner: None,
            starred: BTreeSet::new(),
            extra: Extra::new(),
        }
    }
}

/// A folder that isn't a repository, such as the one several are cloned in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderConfig {
    pub path: PathBuf,
    /// The GitHub owner it's listed under, as picked when it was added or
    /// since. `None` puts it with the projects that aren't on GitHub.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub starred: bool,
    #[serde(flatten)]
    pub extra: Extra,
}

impl FolderConfig {
    pub fn new(path: PathBuf, owner: Option<String>) -> Self {
        Self {
            path,
            owner,
            starred: false,
            extra: Extra::new(),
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
    /// the merged config, now on disk. While another copy is saving it
    /// waits, up to `wait` if there's one.
    pub fn save_merged(
        &self,
        base: &Config,
        path: &Path,
        wait: Option<Duration>,
    ) -> Result<Config> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        // Held until the merged file is in place, so two copies saving at
        // once take turns.
        let lock = fs::File::create(path.with_extension("json.lock"))?;
        match wait {
            None => lock.lock()?,
            Some(wait) => {
                let until = Instant::now() + wait;
                while let Err(error) = lock.try_lock() {
                    match error {
                        fs::TryLockError::WouldBlock if Instant::now() < until => {
                            std::thread::sleep(Duration::from_millis(10));
                        }
                        error => return Err(error).context("another Heatblast is saving"),
                    }
                }
            }
        }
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

    /// Writes it so a crash or power cut can't leave a half-written or
    /// empty config, and through a link if the config is one.
    fn write(&self, path: &Path) -> Result<()> {
        let text = serde_json::to_string_pretty(self)? + "\n";
        crate::safe_write::write(path, text.as_bytes(), None)
            .with_context(|| format!("could not save {}", crate::paths::display(path)))
    }

    pub fn project(&self, path: &Path) -> Option<&ProjectConfig> {
        self.projects.iter().find(|p| p.path == path)
    }

    pub fn project_mut(&mut self, path: &Path) -> Option<&mut ProjectConfig> {
        self.projects.iter_mut().find(|p| p.path == path)
    }

    pub fn folder(&self, path: &Path) -> Option<&FolderConfig> {
        self.folders.iter().find(|f| f.path == path)
    }

    pub fn folder_mut(&mut self, path: &Path) -> Option<&mut FolderConfig> {
        self.folders.iter_mut().find(|f| f.path == path)
    }
}

/// A three-way merge: `ours` and `theirs` both started from `base`. Each
/// project is merged whole, and ours wins where both changed it.
pub fn merge(base: &Config, ours: &Config, theirs: &Config) -> Config {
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
        let Some(theirs) = find(&projects, &project.path).and_then(|ix| projects.get_mut(ix))
        else {
            projects.push(project.clone());
            continue;
        };
        // Added by both copies: each changed what it did since a project just
        // added, so neither erases the other's stars or shared files.
        let added = ProjectConfig::new(project.path.clone());
        merge_project(before.unwrap_or(&added), project, theirs);
    }
    Config {
        version: VERSION,
        projects,
        folders: merge_folders(&base.folders, &ours.folders, &theirs.folders),
        layout: merge_layout(&base.layout, &ours.layout, &theirs.layout),
        theme: pick(base.theme, ours.theme, theirs.theme),
        font: pick(base.font, ours.font, theirs.font),
        extra: merge_extra(&base.extra, &ours.extra, &theirs.extra),
        layout_extra: merge_extra(&base.layout_extra, &ours.layout_extra, &theirs.layout_extra),
    }
}

/// Ours if it changed here, or else theirs.
fn pick<T: PartialEq>(base: T, ours: T, theirs: T) -> T {
    if ours != base { ours } else { theirs }
}

/// Each part by itself: showing only starred worktrees in one copy doesn't
/// undo the panel picked in the other.
fn merge_layout(base: &Layout, ours: &Layout, theirs: &Layout) -> Layout {
    Layout {
        left: pick(base.left, ours.left, theirs.left),
        right: pick(base.right, ours.right, theirs.right),
        panel: pick(base.panel, ours.panel, theirs.panel),
        starred: pick(base.starred, ours.starred, theirs.starred),
        side_tabs: pick(base.side_tabs, ours.side_tabs, theirs.side_tabs),
    }
}

/// As the projects are: ones added or removed here are, and what changed in
/// one here wins.
fn merge_folders(
    base: &[FolderConfig],
    ours: &[FolderConfig],
    theirs: &[FolderConfig],
) -> Vec<FolderConfig> {
    fn find<'a>(list: &'a [FolderConfig], folder: &FolderConfig) -> Option<&'a FolderConfig> {
        list.iter().find(|f| f.path == folder.path)
    }
    let mut merged = theirs.to_vec();
    merged.retain(|f| find(base, f).is_none() || find(ours, f).is_some());
    for folder in ours {
        let before = find(base, folder);
        if before == Some(folder) {
            continue;
        }
        match merged.iter_mut().find(|f| f.path == folder.path) {
            None => merged.push(folder.clone()),
            Some(theirs) => {
                // Added by both copies: each changed what isn't as it's added.
                let added = FolderConfig::new(folder.path.clone(), None);
                let before = before.unwrap_or(&added);
                *theirs = FolderConfig {
                    path: folder.path.clone(),
                    owner: pick(&before.owner, &folder.owner, &theirs.owner).clone(),
                    starred: pick(before.starred, folder.starred, theirs.starred),
                    extra: merge_extra(&before.extra, &folder.extra, &theirs.extra),
                };
            }
        }
    }
    merged
}

fn merge_project(base: &ProjectConfig, ours: &ProjectConfig, theirs: &mut ProjectConfig) {
    if ours.base_branch != base.base_branch {
        theirs.base_branch.clone_from(&ours.base_branch);
    }
    if ours.collapsed != base.collapsed {
        theirs.collapsed = ours.collapsed;
    }
    if ours.owner != base.owner {
        theirs.owner.clone_from(&ours.owner);
    }
    let unstarred = |path: &PathBuf| base.starred.contains(path) && !ours.starred.contains(path);
    theirs.starred.retain(|path| !unstarred(path));
    let starred = ours.starred.difference(&base.starred).cloned();
    theirs.starred.extend(starred);
    theirs.extra = merge_extra(&base.extra, &ours.extra, &theirs.extra);
    theirs.shared_files.retain(|entry| {
        !base.shared_files.iter().any(|file| file.path == entry.path)
            || ours.shared_files.iter().any(|file| file.path == entry.path)
    });
    for file in &ours.shared_files {
        if base.shared_files.contains(file) {
            continue;
        }
        if let Some(entry) = theirs
            .shared_files
            .iter_mut()
            .find(|entry| entry.path == file.path)
        {
            let before = base.shared_files.iter().find(|b| b.path == file.path);
            let extra = merge_extra(
                before.map_or(&Extra::new(), |before| &before.extra),
                &file.extra,
                &entry.extra,
            );
            *entry = SharedFile {
                extra,
                ..file.clone()
            };
        } else {
            theirs.shared_files.push(file.clone());
        }
    }
}

/// Unknown settings merged key by key, as projects are: a key changed here
/// since `base` takes this copy's value, or goes if it's gone here, and
/// every other key is as the other copy left it. This copy never changes
/// them itself, so in practice they're the other copy's.
fn merge_extra(base: &Extra, ours: &Extra, theirs: &Extra) -> Extra {
    let mut merged = theirs.clone();
    for (key, value) in ours {
        if base.get(key) != Some(value) {
            merged.insert(key.clone(), value.clone());
        }
    }
    for key in base.keys() {
        if !ours.contains_key(key) {
            merged.remove(key);
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_tolerates_missing_fields() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        assert_eq!(Config::load(&path).unwrap(), Config::default());

        let mut config = Config::default();
        let mut project = ProjectConfig::new("/src/app".into());
        project.shared_files.push(SharedFile {
            path: ".env".into(),
            ..SharedFile::default()
        });
        config.projects.push(project);
        let saved = config.save_merged(&Config::default(), &path, None).unwrap();
        config.version = VERSION;
        assert_eq!(saved, config);
        assert_eq!(Config::load(&path).unwrap(), config);

        fs::write(
            &path,
            r#"{"projects":[{"path":"/x","shared_files":[{"path":".env","mode":"copy"}]}]}"#,
        )
        .unwrap();
        let loaded = Config::load(&path).unwrap();
        // Copy, from before copies moved to .worktreeinclude, still copies.
        assert_eq!(
            loaded.projects[0].shared_files[0].mode,
            crate::shared_files::ShareMode::Copy
        );

        // Older files have no version, and read as version 0.
        assert_eq!(loaded.version, 0);
        assert!(!loaded.is_newer());

        // A panel from a newer copy opens as the default; a known one stays.
        let layout = |panel: &str| {
            let left = r#"{"open":true,"width":264}"#;
            let json =
                format!(r#"{{"layout":{{"left":{left},"right":{left},"panel":"{panel}"}}}}"#);
            fs::write(&path, json).unwrap();
            Config::load(&path).unwrap().layout.panel
        };
        assert_eq!(layout("someday"), Panel::Files);
        assert_eq!(layout("history"), Panel::History);

        fs::write(&path, "not json").unwrap();
        assert!(Config::load(&path).is_err());
        // A broken file is never saved over.
        assert!(config.save_merged(&Config::default(), &path, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "not json");
    }

    #[test]
    fn folders_are_kept_and_merged_as_projects_are() {
        let folder = |path: &str, owner: Option<&str>| {
            FolderConfig::new(path.into(), owner.map(String::from))
        };
        // A file without any has no trace of them.
        let text = serde_json::to_string(&Config::default()).unwrap();
        assert!(!text.contains("folders"), "{text}");

        let start = Config {
            folders: vec![folder("/work", Some("acme")), folder("/old", None)],
            ..Config::default()
        };
        let text = serde_json::to_string(&start).unwrap();
        assert_eq!(serde_json::from_str::<Config>(&text).unwrap(), start);

        // One copy moves /work, removes /old and adds /mine; the other stars
        // /work and adds /theirs.
        let (mut ours, mut theirs) = (start.clone(), start.clone());
        ours.folders[0].owner = None;
        ours.folders[1] = folder("/mine", None);
        theirs.folders[0].starred = true;
        theirs.folders.push(folder("/theirs", Some("acme")));
        let mut work = folder("/work", None);
        work.starred = true;
        assert_eq!(
            merge(&start, &ours, &theirs).folders,
            [work, folder("/theirs", Some("acme")), folder("/mine", None)]
        );
    }

    #[test]
    fn two_copies_keep_each_other_s_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut start = Config::default();
        start.projects.push(ProjectConfig::new("/shared".into()));
        start.projects.push(ProjectConfig::new("/old".into()));
        let start = start.save_merged(&Config::default(), &path, None).unwrap();

        // Both copies read the same file.
        let (base_a, mut a) = (start.clone(), start.clone());
        let (base_b, mut b) = (start.clone(), start.clone());

        // A adds a project and moves the sidebar; B removes one and sets a
        // base branch on the shared one.
        a.projects.push(ProjectConfig::new("/from-a".into()));
        a.layout.left.width = 300.;
        a.save_merged(&base_a, &path, None).unwrap();
        b.projects.retain(|p| p.path != Path::new("/old"));
        b.project_mut(Path::new("/shared")).unwrap().base_branch = Some("develop".into());
        let merged = b.save_merged(&base_b, &path, None).unwrap();

        let paths: Vec<_> = merged.projects.iter().map(|p| p.path.clone()).collect();
        assert_eq!(paths, [PathBuf::from("/shared"), PathBuf::from("/from-a")]);
        assert_eq!(merged.projects[0].base_branch.as_deref(), Some("develop"));
        assert_eq!(merged.layout.left.width, 300.);
        assert_eq!(Config::load(&path).unwrap(), merged);
    }

    #[test]
    fn keeps_a_folded_project_folded() {
        let base = Config {
            projects: vec![
                ProjectConfig::new("/a".into()),
                ProjectConfig::new("/b".into()),
            ],
            ..Config::default()
        };
        // Folded here, while another copy changed the other project.
        let mut ours = base.clone();
        ours.project_mut(Path::new("/a")).unwrap().collapsed = true;
        let mut theirs = base.clone();
        theirs.project_mut(Path::new("/b")).unwrap().base_branch = Some("dev".into());
        let merged = merge(&base, &ours, &theirs);
        assert!(merged.project(Path::new("/a")).unwrap().collapsed);
        assert!(!merged.project(Path::new("/b")).unwrap().collapsed);

        // Written only when folded, so older files read the same.
        let json = serde_json::to_string(&merged).unwrap();
        assert_eq!(json.matches("collapsed").count(), 1);
        let read: Config = serde_json::from_str(&json).unwrap();
        assert_eq!(read, merged);
    }

    #[test]
    fn keeps_a_folded_project_folded_and_merges_the_fold() {
        let mut ours = Config::default();
        ours.projects.push(ProjectConfig::new("/app".into()));
        let base = ours.clone();
        ours.project_mut(Path::new("/app")).unwrap().collapsed = true;

        // Another copy changed something else about the same project.
        let mut theirs = base.clone();
        theirs.project_mut(Path::new("/app")).unwrap().base_branch = Some("dev".into());
        let merged = merge(&base, &ours, &theirs);
        assert!(merged.projects[0].collapsed);
        assert_eq!(merged.projects[0].base_branch.as_deref(), Some("dev"));

        // Written only when folded, and read back the same.
        let json = serde_json::to_string(&merged).unwrap();
        assert!(json.contains("\"collapsed\":true"));
        assert_eq!(serde_json::from_str::<Config>(&json).unwrap(), merged);
        let open = serde_json::to_string(&base).unwrap();
        assert!(!open.contains("collapsed"));
    }

    #[test]
    fn two_copies_can_change_different_shared_paths_in_one_project() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut base = Config::default();
        let mut project = ProjectConfig::new("/shared".into());
        project.shared_files.push(SharedFile {
            path: ".env.old".into(),
            ..SharedFile::default()
        });
        base.projects.push(project);
        let base = base.save_merged(&Config::default(), &path, None).unwrap();

        let mut first = base.clone();
        first.projects[0].shared_files.clear();
        first.save_merged(&base, &path, None).unwrap();

        let mut second = base.clone();
        let added = SharedFile {
            path: ".env.new".into(),
            ..SharedFile::default()
        };
        second.projects[0].shared_files.push(added.clone());
        let merged = second.save_merged(&base, &path, None).unwrap();
        assert_eq!(merged.projects[0].shared_files, [added]);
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
        assert!(config.save_merged(&config, &path, None).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), newer);
    }

    #[test]
    fn settings_from_a_newer_copy_survive_a_save_by_this_one() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let side = r#"{"open":true,"width":264}"#;
        let file = |project_key: &str| {
            format!(
                r#"{{
                    "version": 1,
                    "top": [1, 2],
                    "layout": {{"left": {side}, "right": {side}, "dock": "bottom"}},
                    "projects": [
                        {{"path": "/a", "{project_key}": {{"x": 1}},
                          "shared_files": [{{"path": ".env", "lazy": true}}]}},
                        {{"path": "/b", "colour": "red"}}
                    ]
                }}"#
            )
        };
        fs::write(&path, file("icon")).unwrap();
        let base = Config::load(&path).unwrap();
        // Another copy adds a setting after this one read the file.
        fs::write(&path, file("pinned")).unwrap();

        // This copy changes a project, its shared file, and the layout.
        let mut ours = base.clone();
        let a = ours.project_mut(Path::new("/a")).unwrap();
        a.collapsed = true;
        a.shared_files[0].mode = crate::shared_files::ShareMode::Copy;
        ours.layout.left.width = 300.;
        ours.save_merged(&base, &path, None).unwrap();

        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["top"], serde_json::json!([1, 2]));
        assert_eq!(saved["layout"]["dock"], "bottom");
        assert_eq!(saved["layout"]["left"]["width"], 300.);
        let a = &saved["projects"][0];
        assert_eq!(a["collapsed"], true);
        assert_eq!(a["pinned"], serde_json::json!({"x": 1}));
        assert_eq!(a["shared_files"][0]["lazy"], true);
        assert_eq!(a["shared_files"][0]["mode"], "copy");
        assert_eq!(saved["projects"][1]["colour"], "red");
        // And what this copy last read is what it would write unchanged.
        let reread = Config::load(&path).unwrap();
        assert_eq!(serde_json::to_value(&reread).unwrap(), saved);
    }

    #[test]
    fn a_project_added_by_both_copies_keeps_what_only_theirs_knows() {
        let mut theirs = Config::default();
        let mut project = ProjectConfig::new("/p".into());
        project.extra.insert("pinned".into(), true.into());
        theirs.projects.push(project);
        let mut ours = Config::default();
        let mut project = ProjectConfig::new("/p".into());
        project.collapsed = true;
        ours.projects.push(project);
        let merged = merge(&Config::default(), &ours, &theirs);
        assert!(merged.projects[0].collapsed);
        assert_eq!(merged.projects[0].extra["pinned"], true);
    }

    #[test]
    fn stars_from_two_copies_are_both_kept() {
        let with = |starred: &[&str]| {
            let mut config = Config::default();
            let mut project = ProjectConfig::new("/p".into());
            project.starred = starred.iter().map(PathBuf::from).collect();
            config.projects.push(project);
            config
        };
        // Here `b` was starred and `a` unstarred; there, `c` was starred.
        let merged = merge(&with(&["/a"]), &with(&["/b"]), &with(&["/a", "/c"]));
        assert_eq!(merged, {
            let mut expected = with(&["/b", "/c"]);
            expected.version = VERSION;
            expected
        });
        let json = serde_json::to_string(&with(&[])).unwrap();
        assert!(!json.contains("starred"), "nothing to say: {json}");
    }

    #[test]
    fn layout_changes_from_two_copies_are_both_kept() {
        let base = Config::default();
        let (mut ours, mut theirs) = (base.clone(), base.clone());
        ours.layout.starred = true;
        ours.layout.left.width = 300.;
        theirs.layout.panel = Panel::History;
        theirs.layout.side_tabs = true;
        theirs.layout.left.width = 400.;
        let expected = Layout {
            starred: true,
            side_tabs: true,
            panel: Panel::History,
            // Both changed it: ours.
            left: ours.layout.left,
            ..base.layout
        };
        assert_eq!(merge(&base, &ours, &theirs).layout, expected);
        // And turned off again here, it's off.
        let mut off = ours.clone();
        off.layout.starred = false;
        assert!(!merge(&ours, &off, &ours).layout.starred);
    }

    #[test]
    fn a_project_added_by_both_copies_keeps_both_ones_settings() {
        let file = |path: &str| -> SharedFile {
            serde_json::from_value(serde_json::json!({ "path": path })).unwrap()
        };
        let mut theirs = Config::default();
        let mut project = ProjectConfig::new("/p".into());
        project.starred = ["/a".into()].into();
        project.shared_files = vec![file(".env")];
        project.base_branch = Some("develop".into());
        theirs.projects.push(project.clone());
        // Just added here, by a copy that hadn't heard of it.
        let mut ours = Config::default();
        ours.projects.push(ProjectConfig::new("/p".into()));
        let merged = merge(&Config::default(), &ours, &theirs);
        assert_eq!(merged.projects, [project.clone()]);

        ours.projects[0].starred = ["/b".into()].into();
        project.starred.insert("/b".into());
        let merged = merge(&Config::default(), &ours, &theirs);
        assert_eq!(merged.projects, [project]);
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_config_stays_a_link() {
        // Dotfiles kept in a repository and linked into place.
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("dotfiles-config.json");
        let path = dir.path().join("config.json");
        std::os::unix::fs::symlink(&real, &path).unwrap();
        let mut config = Config::default();
        config.projects.push(ProjectConfig::new("/p".into()));
        config.save_merged(&Config::default(), &path, None).unwrap();
        assert!(
            fs::symlink_metadata(&path)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(Config::load(&real).unwrap().projects.len(), 1);
    }

    /// The usual theme and font aren't written, and ones only a newer copy
    /// has leave the rest of the file readable.
    #[test]
    fn a_theme_and_font_are_read_and_written() {
        let config = Config {
            theme: Theme::CatppuccinMocha,
            font: MonoFont::System,
            ..Config::default()
        };
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["theme"], "catppuccin-mocha");
        assert_eq!(json["font"], "system");
        assert_eq!(serde_json::from_value::<Config>(json).unwrap(), config);
        let json = serde_json::to_value(Config::default()).unwrap();
        assert!(json.get("theme").is_none() && json.get("font").is_none());

        let newer = r#"{"theme": "solarized", "font": 3, "projects": [{"path": "/a"}]}"#;
        let config: Config = serde_json::from_str(newer).unwrap();
        assert_eq!(config.theme, Theme::HeatblastDark);
        assert_eq!(config.font, MonoFont::JetbrainsMono);
        assert_eq!(config.projects.len(), 1);
    }
}
