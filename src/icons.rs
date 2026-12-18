//! The app's own icons, from Lucide, and the asset source that serves them.
//!
//! The icons are copied from a Lucide release by
//! `scripts/update-lucide-icons.py` and embedded in the binary. They're
//! served at `icons/<name>.svg`, the paths gpui-component asks for
//! too, so its search bar gets the same icons.

use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Pixels, SharedString, Styled, Svg, px, svg};

/// An icon Heatblast draws. Each is a Lucide icon of the same name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Icon {
    ArrowUp,
    ChevronDown,
    ChevronRight,
    EllipsisVertical,
    Files,
    GitBranch,
    House,
    Link,
    PanelLeft,
    PanelRight,
    Plus,
    RefreshCw,
    Settings,
    Trash,
    X,
}

impl Icon {
    #[cfg(test)]
    pub const ALL: [Icon; 15] = [
        Icon::ArrowUp,
        Icon::ChevronDown,
        Icon::ChevronRight,
        Icon::EllipsisVertical,
        Icon::Files,
        Icon::GitBranch,
        Icon::House,
        Icon::Link,
        Icon::PanelLeft,
        Icon::PanelRight,
        Icon::Plus,
        Icon::RefreshCw,
        Icon::Settings,
        Icon::Trash,
        Icon::X,
    ];

    pub fn path(self) -> &'static str {
        match self {
            Icon::ArrowUp => "icons/arrow-up.svg",
            Icon::ChevronDown => "icons/chevron-down.svg",
            Icon::ChevronRight => "icons/chevron-right.svg",
            Icon::EllipsisVertical => "icons/ellipsis-vertical.svg",
            Icon::Files => "icons/files.svg",
            Icon::GitBranch => "icons/git-branch.svg",
            Icon::House => "icons/house.svg",
            Icon::Link => "icons/link.svg",
            Icon::PanelLeft => "icons/panel-left.svg",
            Icon::PanelRight => "icons/panel-right.svg",
            Icon::Plus => "icons/plus.svg",
            Icon::RefreshCw => "icons/refresh-cw.svg",
            Icon::Settings => "icons/settings.svg",
            Icon::Trash => "icons/trash.svg",
            Icon::X => "icons/x.svg",
        }
    }

    /// The icon at `size`, tinted `color`. GPUI tints an SVG with its own
    /// text colour, not its parent's, so a caller that changes colour on
    /// hover must change the icon's too, with a group hover.
    pub fn sized(self, size: Pixels, color: Hsla) -> Svg {
        svg()
            .path(self.path())
            .size(size)
            .flex_none()
            .text_color(color)
    }

    /// The icon at the app's usual 14-point size.
    pub fn view(self, color: Hsla) -> Svg {
        self.sized(px(14.), color)
    }
}

macro_rules! embedded {
    ($($name:literal),* $(,)?) => {
        /// Every embedded icon by served path, sorted for binary search.
        static EMBEDDED: &[(&str, &[u8])] = &[
            $((
                concat!("icons/", $name, ".svg"),
                include_bytes!(concat!("../assets/lucide/icons/", $name, ".svg")),
            ),)*
        ];
    };
}

// Sorted by file name, as the lookup's binary search needs: `eye-off.svg`
// comes before `eye.svg`.
embedded!(
    "arrow-up",
    "asterisk",
    "case-sensitive",
    "check",
    "chevron-down",
    "chevron-left",
    "chevron-right",
    "copy",
    "delete",
    "ellipsis-vertical",
    "external-link",
    "eye-off",
    "eye",
    "file",
    "files",
    "git-branch",
    "house",
    "inbox",
    "link",
    "minus",
    "panel-left",
    "panel-right",
    "plus",
    "refresh-cw",
    "replace",
    "search",
    "settings",
    "trash",
    "whole-word",
    "x",
);

/// gpui-component calls its close icon `close.svg`; Lucide calls it `x`.
const ALIASES: &[(&str, &str)] = &[("icons/close.svg", "icons/x.svg")];

/// Serves the embedded icons to GPUI.
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> anyhow::Result<Option<Cow<'static, [u8]>>> {
        Ok(lookup(path).map(Cow::Borrowed))
    }

    fn list(&self, path: &str) -> anyhow::Result<Vec<SharedString>> {
        Ok(EMBEDDED
            .iter()
            .map(|(served, _)| *served)
            .chain(ALIASES.iter().map(|(alias, _)| *alias))
            .filter(|served| served.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

fn lookup(path: &str) -> Option<&'static [u8]> {
    let path = ALIASES
        .iter()
        .find(|(alias, _)| *alias == path)
        .map_or(path, |(_, target)| target);
    EMBEDDED
        .binary_search_by(|(served, _)| (*served).cmp(path))
        .ok()
        .map(|ix| EMBEDDED[ix].1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Image, ImageFormat};
    use gpui_component::{IconName, IconNamed};

    #[test]
    fn serves_every_icon_heatblast_draws() {
        for icon in Icon::ALL {
            assert!(lookup(icon.path()).is_some(), "{icon:?} isn't embedded");
        }
        assert!(
            EMBEDDED.windows(2).all(|w| w[0].0 < w[1].0),
            "icons must stay sorted for binary search"
        );
    }

    /// The editor's icons come from gpui-component, which names them itself.
    /// If a release renames one, this fails instead of the editor drawing a
    /// blank button.
    #[test]
    fn serves_the_editors_icons() {
        let editor_icons = [
            IconName::Asterisk,
            IconName::CaseSensitive,
            IconName::Check,
            IconName::ChevronDown,
            IconName::ChevronLeft,
            IconName::ChevronRight,
            IconName::Close,
            IconName::Copy,
            IconName::Delete,
            IconName::ExternalLink,
            IconName::Eye,
            IconName::EyeOff,
            IconName::File,
            IconName::Inbox,
            IconName::Minus,
            IconName::Plus,
            IconName::Replace,
            IconName::Search,
            IconName::WholeWord,
        ];
        for icon in editor_icons {
            let path = icon.path();
            assert!(lookup(&path).is_some(), "the editor's {path} isn't served");
        }
    }

    #[test]
    fn lists_by_prefix() {
        let listed = Assets.list("icons/").unwrap();
        assert_eq!(listed.len(), EMBEDDED.len() + ALIASES.len());
        assert!(Assets.list("elsewhere/").unwrap().is_empty());
        assert!(Assets.load("icons/missing.svg").unwrap().is_none());
    }

    #[gpui::test]
    fn every_icon_parses(cx: &mut gpui::TestAppContext) {
        let renderer = cx.update(|cx| cx.svg_renderer());
        for (path, bytes) in EMBEDDED {
            Image::from_bytes(ImageFormat::Svg, bytes.to_vec())
                .to_image_data(renderer.clone())
                .unwrap_or_else(|e| panic!("{path} doesn't parse: {e}"));
        }
    }
}
