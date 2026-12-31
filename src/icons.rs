//! The app's own icons, from Lucide, and the asset source that serves them.
//!
//! The icons are copied from a Lucide release by
//! `scripts/update-lucide-icons.py` and embedded in the binary. They're
//! served at `icons/<name>.svg`, the paths gpui-component asks for
//! too, so its search bar gets the same icons.

use std::borrow::Cow;

use gpui::{AssetSource, Hsla, Pixels, SharedString, Styled, Svg, px, svg};

/// Defines `Icon` from one list: each variant and the Lucide icon it is.
/// `scripts/update-lucide-icons.py` reads the list from here.
macro_rules! icons {
    ($($variant:ident => $name:literal,)*) => {
        /// An icon Heatblast draws.
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum Icon {
            $($variant,)*
        }

        impl Icon {
            #[cfg(test)]
            pub const ALL: &[Icon] = &[$(Icon::$variant,)*];

            pub fn path(self) -> &'static str {
                match self {
                    $(Icon::$variant => concat!("icons/", $name, ".svg"),)*
                }
            }
        }
    };
}

icons! {
    ArrowUp => "arrow-up",
    // Find in Files' options: as typed, match case and whole word.
    Asterisk => "asterisk",
    CaseSensitive => "case-sensitive",
    Check => "check",
    ChevronDown => "chevron-down",
    ChevronRight => "chevron-right",
    Columns2 => "columns-2",
    Copy => "copy",
    EllipsisVertical => "ellipsis-vertical",
    FilePlus => "file-plus",
    FileText => "file-text",
    Files => "files",
    Folder => "folder",
    FolderOpen => "folder-open",
    FolderPlus => "folder-plus",
    GitBranch => "git-branch",
    // Lucide's `history`, renamed.
    History => "rotate-ccw-clock",
    House => "house",
    Link => "link",
    List => "list",
    Minus => "minus",
    PanelLeft => "panel-left",
    PanelRight => "panel-right",
    PanelTop => "panel-top",
    Pencil => "pencil",
    Plus => "plus",
    RefreshCw => "refresh-cw",
    Search => "search",
    Settings => "settings",
    Star => "star",
    Trash => "trash",
    Undo2 => "undo-2",
    WholeWord => "whole-word",
    X => "x",
}

/// The Lucide icons gpui-component draws in the parts Heatblast uses: the
/// editor's search bar and gutter, the dropdown, lists and menus. The
/// import copies these too, and a test checks them against the library's
/// own names.
#[cfg(test)]
const LIBRARY_ICONS: &[&str] = &[
    "asterisk",
    "case-sensitive",
    "check",
    "chevron-down",
    "chevron-left",
    "chevron-right",
    "copy",
    "delete",
    "external-link",
    "eye",
    "eye-off",
    "file",
    "inbox",
    "minus",
    "plus",
    "replace",
    "search",
    "whole-word",
    "x",
];

impl Icon {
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

mod embedded;
use embedded::EMBEDDED;

/// Heatblast's own icons: the flame from its logo, filled and in outline.
const FLAME: (&str, &[u8]) = ("flame/lit.svg", include_bytes!("../assets/flame/lit.svg"));
const FLAME_QUIET: (&str, &[u8]) = (
    "flame/quiet.svg",
    include_bytes!("../assets/flame/quiet.svg"),
);

/// The logo's flame, filled if it's lit or else in outline.
pub fn flame(lit: bool, size: Pixels, color: Hsla) -> Svg {
    let (path, _) = if lit { FLAME } else { FLAME_QUIET };
    svg().path(path).size(size).flex_none().text_color(color)
}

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
            .chain([FLAME.0, FLAME_QUIET.0])
            .filter(|served| served.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

fn lookup(path: &str) -> Option<&'static [u8]> {
    if let Some((_, flame)) = [FLAME, FLAME_QUIET].iter().find(|(at, _)| *at == path) {
        return Some(flame);
    }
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
    fn embeds_exactly_the_icons_listed() {
        let listed: std::collections::BTreeSet<String> = Icon::ALL
            .iter()
            .map(|icon| icon.path().to_string())
            .chain(LIBRARY_ICONS.iter().map(|name| format!("icons/{name}.svg")))
            .collect();
        let embedded: std::collections::BTreeSet<String> =
            EMBEDDED.iter().map(|(path, _)| path.to_string()).collect();
        assert_eq!(
            listed, embedded,
            "run scripts/update-lucide-icons.py after changing the lists"
        );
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
            let name = path.trim_start_matches("icons/").trim_end_matches(".svg");
            assert!(
                LIBRARY_ICONS.contains(&name) || name == "close",
                "the editor's {path} isn't listed"
            );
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
