//! File and folder icons from Material Icon Theme, matched the way VS Code
//! matches an icon theme's rules.
//!
//! The icons and rules come from the published extension through
//! `scripts/update-material-icons.py`, and are embedded in the binary.

mod embedded;

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use gpui::{Image, ImageFormat, ImageSource, Img, Pixels, Styled, img, px};
use serde::Deserialize;

/// The size icons are drawn at. The import gives every icon a 16×16 size,
/// which GPUI rasterises at 32×32 pixels: exact at 16 points on Retina.
pub const SIZE: Pixels = px(16.);

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Rules {
    file: String,
    folder: String,
    folder_expanded: String,
    file_names: HashMap<String, String>,
    file_extensions: HashMap<String, String>,
    folder_names: HashMap<String, String>,
    folder_names_expanded: HashMap<String, String>,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    serde_json::from_str(embedded::MAPPING).expect("the embedded icon rules are valid JSON")
});

/// Decoded images are kept, so each icon is hashed once and GPUI's image
/// cache sees the same image every frame.
static IMAGES: LazyLock<Mutex<HashMap<&'static str, Arc<Image>>>> = LazyLock::new(Default::default);

/// The icon for a file, from its name: an exact file name first, then each
/// extension from the longest, so `app.test.ts` tries `test.ts` before `ts`.
pub fn file_icon_name(name: &str) -> &'static str {
    let rules = &*RULES;
    let name = name.to_lowercase();
    let found = rules.file_names.get(&name).or_else(|| {
        name.match_indices('.')
            .map(|(ix, _)| &name[ix + 1..])
            .filter(|ext| !ext.is_empty())
            .find_map(|ext| rules.file_extensions.get(ext))
    });
    embedded_name(found.unwrap_or(&rules.file))
}

/// The icon for a folder, closed or open, from its name.
pub fn folder_icon_name(name: &str, open: bool) -> &'static str {
    let rules = &*RULES;
    let name = name.to_lowercase();
    let (named, default) = if open {
        (&rules.folder_names_expanded, &rules.folder_expanded)
    } else {
        (&rules.folder_names, &rules.folder)
    };
    embedded_name(named.get(&name).unwrap_or(default))
}

/// An image element for a file's icon.
pub fn file_icon(name: &str) -> Img {
    icon(file_icon_name(name))
}

/// An image element for a folder's icon.
pub fn folder_icon(name: &str, open: bool) -> Img {
    icon(folder_icon_name(name, open))
}

fn icon(name: &'static str) -> Img {
    img(ImageSource::Image(image(name))).size(SIZE).flex_none()
}

fn image(name: &'static str) -> Arc<Image> {
    let mut images = IMAGES.lock().unwrap_or_else(|e| e.into_inner());
    images
        .entry(name)
        .or_insert_with(|| {
            let bytes = svg_bytes(name).unwrap_or_default();
            Arc::new(Image::from_bytes(ImageFormat::Svg, bytes.to_vec()))
        })
        .clone()
}

fn svg_bytes(name: &str) -> Option<&'static [u8]> {
    embedded::ICONS
        .binary_search_by(|(icon, _)| (*icon).cmp(name))
        .ok()
        .map(|ix| embedded::ICONS[ix].1)
}

/// The `'static` name of an embedded icon. Rules only name embedded icons,
/// which the tests check, so the generic file icon is only a safety net.
fn embedded_name(name: &str) -> &'static str {
    match embedded::ICONS.binary_search_by(|(icon, _)| (*icon).cmp(name)) {
        Ok(ix) => embedded::ICONS[ix].0,
        Err(_) => "file",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_files_like_vs_code() {
        let cases = [
            ("main.py", "python"),
            ("lib.rs", "rust"),
            ("index.ts", "typescript"),
            ("types.d.ts", "typescript-def"),
            ("App.tsx", "react_ts"),
            ("package.json", "nodejs"),
            ("data.json", "json"),
            ("README.md", "readme"),
            ("notes.md", "markdown"),
            ("CLAUDE.md", "claude"),
            ("Dockerfile", "docker"),
            ("Makefile", "makefile"),
            (".gitignore", "git"),
            // `.env` has no rule of its own; its extension is `env`.
            (".env", "tune"),
            (".env.local", "tune"),
            ("Cargo.toml", "toml"),
            ("Cargo.lock", "lock"),
            ("LICENSE", "license"),
            ("photo.PNG", "image"),
            ("no-extension", "file"),
            ("trailing.", "file"),
        ];
        for (name, icon) in cases {
            assert_eq!(file_icon_name(name), icon, "{name}");
        }
    }

    #[test]
    fn longer_extensions_win() {
        let rules = &*RULES;
        let (compound, icon) = rules
            .file_extensions
            .iter()
            .find(|(ext, icon)| {
                ext.matches('.').count() == 1
                    && rules.file_extensions.get(ext.rsplit('.').next().unwrap()) != Some(icon)
            })
            .expect("the theme has compound extensions");
        assert_eq!(file_icon_name(&format!("name.{compound}")), icon);
    }

    #[test]
    fn matches_folders_open_and_closed() {
        assert_eq!(folder_icon_name("src", false), "folder-src");
        assert_eq!(folder_icon_name("src", true), "folder-src-open");
        assert_eq!(folder_icon_name("SRC", false), "folder-src");
        assert_eq!(folder_icon_name("node_modules", false), "folder-node");
        assert_eq!(folder_icon_name(".github", true), "folder-github-open");
        assert_eq!(folder_icon_name("somewhere", false), "folder");
        assert_eq!(folder_icon_name("somewhere", true), "folder-open");
    }

    #[test]
    fn every_rule_names_an_embedded_icon() {
        let rules = &*RULES;
        let named = rules
            .file_names
            .values()
            .chain(rules.file_extensions.values())
            .chain(rules.folder_names.values())
            .chain(rules.folder_names_expanded.values())
            .chain([&rules.file, &rules.folder, &rules.folder_expanded]);
        for icon in named {
            assert!(svg_bytes(icon).is_some(), "{icon} isn't embedded");
        }
        assert!(
            embedded::ICONS.windows(2).all(|w| w[0].0 < w[1].0),
            "icons must stay sorted for binary search"
        );
    }

    #[gpui::test]
    fn every_icon_renders(cx: &mut gpui::TestAppContext) {
        let renderer = cx.update(|cx| cx.svg_renderer());
        for (name, bytes) in embedded::ICONS {
            let image = Image::from_bytes(ImageFormat::Svg, bytes.to_vec());
            let rendered = image
                .to_image_data(renderer.clone())
                .unwrap_or_else(|e| panic!("{name}.svg doesn't render: {e}"));
            let size = rendered.size(0);
            assert!(
                size.width.0 == 32 && size.height.0 == 32,
                "{name}.svg renders at {size:?}, not the 32×32 pixels a 16-unit icon should"
            );
        }
    }
}
