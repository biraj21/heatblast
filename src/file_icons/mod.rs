//! File and folder icons from Material Icon Theme, matched the way VS Code
//! matches an icon theme's rules, in its order:
//!
//! 1. the name, with the folders it's in for a rule that names them, such
//!    as `.github/workflows`; the rule naming the most folders wins;
//! 2. each extension, from the longest: `app.test.ts` tries `test.ts`
//!    before `ts`;
//! 3. the file's language, as VS Code's own language definitions tell it
//!    from the name, then the extension: `.zshrc` is a shell script.
//!
//! The icons and rules come from the published extension through
//! `scripts/update-material-icons.py`, and are embedded in the binary.

mod embedded;

use std::collections::HashMap;
use std::path::Path;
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
    language_file_names: HashMap<String, String>,
    language_extensions: HashMap<String, String>,
    /// The most folders any rule names, plus the name itself.
    #[serde(skip)]
    deepest: usize,
}

static RULES: LazyLock<Rules> = LazyLock::new(|| {
    let mut rules: Rules =
        serde_json::from_str(embedded::MAPPING).expect("the embedded icon rules are valid JSON");
    rules.deepest = [
        &rules.file_names,
        &rules.folder_names,
        &rules.folder_names_expanded,
    ]
    .iter()
    .flat_map(|section| section.keys())
    .map(|key| key.matches('/').count() + 1)
    .max()
    .unwrap_or(1);
    rules
});

/// Looks `path` up in `section` by its name, and by the folders it's in for
/// rules that name them, the most folders first.
fn by_name<'a>(
    section: &'a HashMap<String, String>,
    path: &Path,
    deepest: usize,
) -> Option<&'a String> {
    let parts: Vec<String> = path
        .components()
        .rev()
        .take(deepest)
        .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
        .collect();
    (1..=parts.len()).rev().find_map(|len| {
        let mut key = parts[..len].to_vec();
        key.reverse();
        section.get(&key.join("/"))
    })
}

/// Each extension of `name`, from the longest.
fn extensions(name: &str) -> impl Iterator<Item = &str> {
    name.match_indices('.')
        .map(|(ix, _)| &name[ix + 1..])
        .filter(|ext| !ext.is_empty())
}

/// Decoded images are kept, so each icon is hashed once and GPUI's image
/// cache sees the same image every frame.
static IMAGES: LazyLock<Mutex<HashMap<&'static str, Arc<Image>>>> = LazyLock::new(Default::default);

/// The icon for a file, from its path: relative to the worktree, or just
/// its name.
pub fn file_icon_name(path: impl AsRef<Path>) -> &'static str {
    let (rules, path) = (&*RULES, path.as_ref());
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let found = by_name(&rules.file_names, path, rules.deepest)
        .or_else(|| extensions(&name).find_map(|ext| rules.file_extensions.get(ext)))
        .or_else(|| rules.language_file_names.get(&name))
        .or_else(|| extensions(&name).find_map(|ext| rules.language_extensions.get(ext)));
    embedded_name(found.unwrap_or(&rules.file))
}

/// The icon for a folder, closed or open, from its path: relative to the
/// worktree, or just its name.
pub fn folder_icon_name(path: impl AsRef<Path>, open: bool) -> &'static str {
    let rules = &*RULES;
    let (named, default) = if open {
        (&rules.folder_names_expanded, &rules.folder_expanded)
    } else {
        (&rules.folder_names, &rules.folder)
    };
    embedded_name(by_name(named, path.as_ref(), rules.deepest).unwrap_or(default))
}

/// An image element for a file's icon.
pub fn file_icon(path: impl AsRef<Path>) -> Img {
    icon(file_icon_name(path))
}

/// An image element for a folder's icon.
pub fn folder_icon(path: impl AsRef<Path>, open: bool) -> Img {
    icon(folder_icon_name(path, open))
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
            // By language, as VS Code's own definitions say.
            (".zshrc", "console"),
            (".bashrc", "console"),
            ("PKGBUILD", "console"),
        ];
        for (name, icon) in cases {
            assert_eq!(file_icon_name(name), icon, "{name}");
        }
    }

    #[test]
    fn rules_can_name_the_folders_a_file_is_in() {
        let rules = &*RULES;
        let (key, icon) = rules
            .file_names
            .iter()
            .find(|(key, icon)| {
                let name = key.rsplit('/').next().unwrap();
                key.contains('/') && file_icon_name(name) != embedded_name(icon)
            })
            .expect("the theme has rules naming folders");
        assert_eq!(
            file_icon_name(format!("deep/{key}")),
            embedded_name(icon),
            "{key}"
        );
        assert_eq!(
            folder_icon_name(".github/workflows", false),
            "folder-gh-workflows"
        );
        assert_eq!(
            folder_icon_name("src/.GitHub/Workflows", true),
            "folder-gh-workflows-open"
        );
        assert_eq!(
            folder_icon_name("workflows", false),
            folder_icon_name("other/workflows", false)
        );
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
        assert_eq!(file_icon_name(format!("name.{compound}")), icon);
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
            .chain(rules.language_file_names.values())
            .chain(rules.language_extensions.values())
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
