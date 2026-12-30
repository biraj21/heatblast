//! The sidebar's projects grouped by GitHub owner, under the owner's picture
//! (`avatars.rs`): when that's read and downloaded, and how it's drawn.

use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::{AnyElement, AppContext as _, Context, RenderImage, div, img, prelude::*, px};

use super::{Project, Workspace};
use crate::{avatars, theme};

/// How long until an owner's picture is looked at again: whether it's a
/// week old by now, or can be downloaded after all.
const LOOK_AGAIN: Duration = Duration::from_secs(60 * 60);

type Download = Arc<dyn Fn(&str) -> anyhow::Result<Vec<u8>> + Send + Sync>;

pub(super) struct Avatars {
    /// By GitHub owner, in lower case.
    pub(super) pictures: HashMap<String, Arc<RenderImage>>,
    /// When each owner's was last looked at.
    pub(super) looked: HashMap<String, Instant>,
    /// Owners whose picture is to be downloaded, one at a time.
    waiting: VecDeque<String>,
    downloading: bool,
    pub(super) folder: Option<PathBuf>,
    pub(super) download: Download,
}

/// The projects of one GitHub owner, or with `None` those not on GitHub.
pub(super) struct OwnerGroup<'a> {
    pub(super) owner: Option<&'a str>,
    /// Each with its place in [`Workspace::projects`].
    pub(super) projects: Vec<(usize, &'a Project)>,
}

impl Avatars {
    pub(super) fn new() -> Self {
        // Tests neither use the network nor see this computer's pictures.
        let (folder, download): (_, Download) = if cfg!(test) {
            (None, Arc::new(|_| anyhow::bail!("not in tests")))
        } else {
            (avatars::folder(), Arc::new(avatars::download))
        };
        Self {
            pictures: HashMap::new(),
            looked: HashMap::new(),
            waiting: VecDeque::new(),
            downloading: false,
            folder,
            download,
        }
    }
}

impl Workspace {
    /// Sees to it that `owner`'s picture is shown: the one kept on disk at
    /// once, however old, then a new one if that's missing or old. Called
    /// at each refresh of a project, and does nothing at most of them.
    pub(super) fn want_avatar(&mut self, owner: &str, cx: &mut Context<Self>) {
        let Some(folder) = self.avatars.folder.clone() else {
            return;
        };
        let owner = owner.to_ascii_lowercase();
        let looked = self.avatars.looked.get(&owner);
        if looked.is_some_and(|at| at.elapsed() < LOOK_AGAIN) {
            return;
        }
        self.avatars.looked.insert(owner.clone(), Instant::now());
        cx.spawn(async move |this, cx| {
            let task_owner = owner.clone();
            let kept = cx
                .background_spawn(async move { avatars::kept(&folder, &task_owner) })
                .await;
            let _ = this.update(cx, |this, cx| {
                let recent = kept.as_ref().is_some_and(|(_, recent)| *recent);
                if let Some((picture, _)) = kept
                    && !this.avatars.pictures.contains_key(&owner)
                {
                    this.set_avatar(owner.clone(), picture, cx);
                }
                if !recent {
                    this.avatars.waiting.push_back(owner);
                    this.download_avatars(cx);
                }
            });
        })
        .detach();
    }

    /// Downloads the pictures waited for, unless that's under way.
    fn download_avatars(&mut self, cx: &mut Context<Self>) {
        if self.avatars.downloading {
            return;
        }
        let (Some(folder), Some(owner)) = (
            self.avatars.folder.clone(),
            self.avatars.waiting.pop_front(),
        ) else {
            return;
        };
        self.avatars.downloading = true;
        let download = self.avatars.download.clone();
        cx.spawn(async move |this, cx| {
            let task_owner = owner.clone();
            let picture = cx
                .background_spawn(async move {
                    avatars::renew(&folder, &task_owner, |owner| download(owner))
                })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.avatars.downloading = false;
                match picture {
                    Ok(picture) => this.set_avatar(owner, picture, cx),
                    // What was shown still is, and it's tried again later.
                    Err(error) => log::debug!("no picture of {owner}: {error:#}"),
                }
                this.download_avatars(cx);
            });
        })
        .detach();
    }

    fn set_avatar(&mut self, owner: String, picture: Arc<RenderImage>, cx: &mut Context<Self>) {
        if let Some(old) = self.avatars.pictures.insert(owner, picture) {
            cx.drop_image(old, None);
        }
        cx.notify();
    }

    /// The projects in the sidebar's order: the owners and their projects as
    /// they were added, then the ones that aren't on GitHub. Each has its
    /// folders first, so they're always in the same place.
    pub(super) fn projects_by_owner(&self) -> Vec<OwnerGroup<'_>> {
        let mut groups: Vec<OwnerGroup> = Vec::new();
        let mut others = Vec::new();
        // The owners' order is their projects': a folder only makes a group
        // when its owner has none.
        let all = || self.projects.iter().enumerate();
        let projects = all().filter(|(_, project)| !project.is_folder);
        let folders = all().filter(|(_, project)| project.is_folder);
        for (ix, project) in projects.chain(folders) {
            let Some(owner) = project.origin.owner.as_deref() else {
                others.push((ix, project));
                continue;
            };
            let same = |group: &&mut OwnerGroup| {
                group.owner.is_some_and(|o| o.eq_ignore_ascii_case(owner))
            };
            match groups.iter_mut().find(same) {
                Some(group) => group.projects.push((ix, project)),
                None => groups.push(OwnerGroup {
                    owner: Some(owner),
                    projects: vec![(ix, project)],
                }),
            }
        }
        if !others.is_empty() {
            groups.push(OwnerGroup {
                owner: None,
                projects: others,
            });
        }
        for group in &mut groups {
            // Keeps the order otherwise.
            group
                .projects
                .sort_by_key(|(_, project)| !project.is_folder);
        }
        groups
    }

    /// The line above an owner's projects, with their picture and name.
    pub(super) fn render_owner(&self, owner: Option<&str>) -> impl IntoElement {
        let name = owner.unwrap_or("Not on GitHub").to_string();
        let selector = name.clone();
        div()
            .debug_selector(move || format!("owner-{selector}"))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .children(owner.map(|owner| self.render_avatar(owner)))
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(theme::muted())
                    .child(name),
            )
            // At least a bit of line, however long the name.
            .child(div().flex_1().min_w(px(12.)).h(px(1.)).bg(theme::border()))
    }

    /// The owner's picture, or their initials on a colour that's always the
    /// same for the name.
    fn render_avatar(&self, owner: &str) -> AnyElement {
        const SIZE: f32 = 18.;
        let key = owner.to_ascii_lowercase();
        match self.avatars.pictures.get(&key) {
            Some(picture) => img(picture.clone())
                .flex_none()
                .size(px(SIZE))
                .rounded(px(4.))
                .into_any_element(),
            None => div()
                .flex_none()
                .size(px(SIZE))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .bg(theme::initials_bg(&key))
                .text_size(px(9.))
                .line_height(px(SIZE))
                .font_weight(gpui::FontWeight::BOLD)
                .text_color(theme::initials_text())
                .child(avatars::initials(owner))
                .into_any_element(),
        }
    }
}
