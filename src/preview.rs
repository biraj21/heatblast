//! Files shown rather than edited: images in a viewer, and a rendered view
//! of Markdown and SVG beside their text.
//!
//! An image a tab opens is read here, whole, and handed to GPUI, which
//! decodes it. SVG is text, so it opens in the editor like any other, with
//! the picture a toggle away, as Markdown has its rendered page.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui::{Image, ImageFormat, ImageSource, SharedString, SharedUri};

/// Bigger images are left to another app. Screenshots and assets in a
/// repository are far smaller; a 50 MB image is a photo library.
pub const MAX_IMAGE_BYTES: u64 = 50 * 1024 * 1024;

/// The image format of a file GPUI can show, by its extension. SVG isn't
/// one: it's text, opened in the editor with a preview.
pub fn image_format(path: &Path) -> Option<ImageFormat> {
    let extension = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match extension.as_str() {
        "png" => ImageFormat::Png,
        "jpg" | "jpeg" => ImageFormat::Jpeg,
        "gif" => ImageFormat::Gif,
        "webp" => ImageFormat::Webp,
        "bmp" => ImageFormat::Bmp,
        "tif" | "tiff" => ImageFormat::Tiff,
        "ico" => ImageFormat::Ico,
        _ => return None,
    })
}

/// What a text file's rendered view is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Markdown,
    Svg,
}

impl Kind {
    pub fn of(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        match extension.as_str() {
            "md" | "markdown" | "mdown" | "mkd" => Some(Kind::Markdown),
            "svg" => Some(Kind::Svg),
            _ => None,
        }
    }
}

/// An image file as read, for the viewer.
#[derive(Clone)]
pub struct ImageFile {
    pub image: Arc<Image>,
    pub format: ImageFormat,
    /// Its size in pixels, when its header says.
    pub size: Option<(u32, u32)>,
    pub bytes: u64,
    /// A hash of its bytes, to tell whether it changed on disk.
    pub hash: u64,
}

impl ImageFile {
    /// `PNG · 1254 × 1254 · 569 KB`.
    pub fn describe(&self) -> SharedString {
        let format = match self.format {
            ImageFormat::Png => "PNG",
            ImageFormat::Jpeg => "JPEG",
            ImageFormat::Gif => "GIF",
            ImageFormat::Webp => "WebP",
            ImageFormat::Bmp => "BMP",
            ImageFormat::Tiff => "TIFF",
            ImageFormat::Ico => "ICO",
            ImageFormat::Svg => "SVG",
            ImageFormat::Pnm => "PNM",
        };
        let mut parts = vec![format.to_string()];
        if let Some((width, height)) = self.size {
            parts.push(format!("{width} × {height}"));
        }
        parts.push(file_size(self.bytes));
        parts.join(" · ").into()
    }
}

fn file_size(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} bytes"),
        1_000..1_000_000 => format!("{:.0} KB", bytes as f64 / 1e3),
        _ => format!("{:.1} MB", bytes as f64 / 1e6),
    }
}

/// The image at `path`, or `None` if there's no file there. Only a regular
/// file is read, up to [`MAX_IMAGE_BYTES`].
pub fn read_image(path: &Path, format: ImageFormat) -> Result<Option<ImageFile>, SharedString> {
    let metadata = match fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Couldn't read it: {error}.").into()),
    };
    if !metadata.is_file() {
        return Err("It isn't a file.".into());
    }
    if metadata.len() > MAX_IMAGE_BYTES {
        return Err(format!(
            "At {:.1} MB, it's too big to show here.",
            metadata.len() as f64 / 1e6
        )
        .into());
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("Couldn't read it: {error}.").into()),
    };
    let size = image::ImageReader::new(Cursor::new(&bytes))
        .with_guessed_format()
        .ok()
        .and_then(|reader| reader.into_dimensions().ok());
    let hash = {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        bytes.hash(&mut hasher);
        hasher.finish()
    };
    Ok(Some(ImageFile {
        bytes: bytes.len() as u64,
        image: Arc::new(Image::from_bytes(format, bytes)),
        format,
        size,
        hash,
    }))
}

/// Where an image a Markdown file names is read from: a path relative to
/// the file's folder, as on GitHub, or a `data:` URL, the image written
/// into the file. `owner` is the preview drawing it: GPUI keeps what it
/// decodes until told to drop it, so each image is tracked by the previews
/// drawing it, and dropped once none is ([`release`]).
///
/// Images from the web aren't fetched: the only thing Heatblast gets from
/// there is the picture of a project's GitHub owner (`avatars.rs`), so
/// opening a README can't call out to a tracking pixel. They show as a
/// placeholder, so it's clear one is there. The placeholder is one small
/// picture, kept for good.
pub fn markdown_image(folder: &Path, owner: u64, uri: &SharedUri) -> ImageSource {
    let url = uri.as_ref();
    if url.starts_with("data:")
        && let Some(source) = embedded_image(url, owner)
    {
        return source;
    }
    if url.contains("://") {
        return ImageSource::Image(web_placeholder());
    }
    local_image(local_image_path(folder, url), owner)
}

/// What an image the previews draw is known by.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Key {
    File(PathBuf),
    /// An image in memory, by its [`Image::id`], a hash of its bytes, and
    /// its format: the bytes decode differently as another format, so the
    /// same bytes said to be a JPEG and a PNG are two images. The decoder
    /// is cached by the same pair ([`Decode`]), so two URLs holding the
    /// same image are one image both here and there.
    Embedded(u64, ImageFormat),
}

/// An image some preview has drawn.
#[derive(Default)]
struct Shown {
    /// The previews that drew it, until each lets go.
    owners: std::collections::HashSet<u64>,
    /// A file's state when last drawn, to tell when it's changed.
    seen: Option<Option<Stamp>>,
    /// An embedded image, decoded from its URL once rather than each draw.
    embedded: Option<Arc<Image>>,
    /// The `data:` URLs, by a hash of each, it was decoded from, to find it
    /// again without decoding.
    urls: std::collections::HashSet<u64>,
    /// What GPUI decoded, to drop when it's no longer wanted. GPUI holds it
    /// anyway; this is only a handle on it.
    image: Option<Arc<gpui::RenderImage>>,
}

type ShownMap = std::collections::HashMap<Key, Shown>;
static SHOWN: std::sync::LazyLock<std::sync::Mutex<ShownMap>> =
    std::sync::LazyLock::new(Default::default);

fn lock_shown() -> std::sync::MutexGuard<'static, ShownMap> {
    SHOWN
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Keeps what GPUI decoded for `key`, to drop it later.
fn keep_decoded(key: &Key, loaded: &Option<Result<Arc<gpui::RenderImage>, gpui::ImageCacheError>>) {
    if let Some(Ok(image)) = loaded
        && let Some(entry) = lock_shown().get_mut(key)
    {
        entry.image = Some(image.clone());
    }
}

/// A local image for the preview. GPUI's own loader reads and decodes it
/// on a background thread, so drawing never waits on the disk. As GPUI
/// keeps what it loaded, each time the image is drawn its file is looked at
/// (a `stat`, not a read), and a changed one is dropped to be read again.
fn local_image(path: PathBuf, owner: u64) -> ImageSource {
    ImageSource::Custom(Arc::new(move |window, cx| {
        let resource = gpui::Resource::Path(Arc::from(path.as_path()));
        if let Some(old) = drawn(&path, owner) {
            cx.remove_asset::<gpui::ImageAssetLoader>(&resource);
            if let Some(old) = old {
                cx.drop_image(old, Some(window));
            }
        }
        let loaded = window.use_asset::<gpui::ImageAssetLoader>(&resource, cx);
        keep_decoded(&Key::File(path.clone()), &loaded);
        loaded
    }))
}

/// An image written into the Markdown as a `data:` URL, or `None` if it
/// isn't one GPUI can show. It's decoded from its URL once, while a
/// preview draws it, and decoded to pixels in the background.
fn embedded_image(url: &str, owner: u64) -> Option<ImageSource> {
    let url_hash = hash_of(url);
    let known = {
        let mut shown = lock_shown();
        shown.iter_mut().find_map(|(key, entry)| {
            entry.urls.contains(&url_hash).then(|| {
                entry.owners.insert(owner);
                (key.clone(), entry.embedded.clone())
            })
        })
    };
    let image = match known {
        Some((_, Some(image))) => image,
        _ => {
            let image = data_url_image(url)?;
            lock_shown()
                .entry(Key::Embedded(image.id, image.format))
                .or_default()
                .urls
                .insert(url_hash);
            image
        }
    };
    Some(tracked_image(image, owner))
}

/// An image in memory, drawn by `owner` (an image tab, an SVG preview, or
/// a Markdown preview's embedded image): decoded to pixels in the
/// background, and dropped from GPUI's cache and the GPU once no owner
/// draws it ([`release`]). Known by its [`Image::id`], a hash of its bytes,
/// as GPUI's decoding is cached by that too.
pub fn tracked_image(image: Arc<Image>, owner: u64) -> ImageSource {
    let key = Key::Embedded(image.id, image.format);
    let image = {
        let mut shown = lock_shown();
        let entry = shown.entry(key.clone()).or_default();
        entry.owners.insert(owner);
        // The same bytes from elsewhere already: the one image.
        entry.embedded.get_or_insert(image).clone()
    };
    ImageSource::Custom(Arc::new(move |window, cx| {
        let loaded = window.use_asset::<EmbeddedDecoder>(&Decode(image.clone()), cx);
        keep_decoded(&key, &loaded);
        loaded
    }))
}

fn hash_of(text: &str) -> u64 {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

/// The entry for the embedded image `url`, if a preview holds it.
#[cfg(test)]
fn embedded_entry<T>(url: &str, f: impl FnOnce(&Shown) -> T) -> Option<T> {
    let url_hash = hash_of(url);
    lock_shown()
        .values()
        .find(|entry| entry.urls.contains(&url_hash))
        .map(f)
}

/// An image to decode, as the decoder's cache knows it: by its bytes and
/// its format. GPUI's own `Image` hashes by its bytes alone, so the same
/// bytes said to be another format would reuse the other's pixels.
#[derive(Clone)]
struct Decode(Arc<Image>);

impl std::hash::Hash for Decode {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.0.id.hash(state);
        self.0.format.hash(state);
    }
}

/// Decodes an embedded image in the background, as GPUI's own decoder
/// does; this one is Heatblast's, so its results can be dropped.
enum EmbeddedDecoder {}

impl gpui::Asset for EmbeddedDecoder {
    type Source = Decode;
    type Output = Result<Arc<gpui::RenderImage>, gpui::ImageCacheError>;

    fn load(
        source: Self::Source,
        cx: &mut gpui::App,
    ) -> impl std::future::Future<Output = Self::Output> + Send + 'static {
        let renderer = cx.svg_renderer();
        async move {
            source
                .0
                .to_image_data(renderer)
                .map_err(|error| gpui::ImageCacheError::Other(Arc::new(error)))
        }
    }
}

/// Notes that `owner` drew the file at `path`. If it changed since it was
/// last drawn, returns what GPUI decoded of the old one (if it had
/// finished), to drop; GPUI's copy is then out of date.
#[allow(clippy::option_option)]
fn drawn(path: &Path, owner: u64) -> Option<Option<Arc<gpui::RenderImage>>> {
    let mut shown = lock_shown();
    let entry = shown.entry(Key::File(path.to_path_buf())).or_default();
    entry.owners.insert(owner);
    let now = stamp(path);
    let changed = entry.seen.is_some_and(|before| before != now);
    entry.seen = Some(now);
    changed.then(|| entry.image.take())
}

/// Forgets `owner`, and returns the images no preview draws anymore.
fn let_go(owner: u64) -> Vec<(Key, Shown)> {
    let mut shown = lock_shown();
    for entry in shown.values_mut() {
        entry.owners.remove(&owner);
    }
    let unused: Vec<Key> = shown
        .iter()
        .filter(|(_, entry)| entry.owners.is_empty())
        .map(|(key, _)| key.clone())
        .collect();
    unused
        .into_iter()
        .filter_map(|key| shown.remove(&key).map(|entry| (key, entry)))
        .collect()
}

/// The preview `owner` is closed or shows its text again: images only it
/// showed are dropped from GPUI's caches and from the GPU.
pub fn release(owner: u64, cx: &mut gpui::App) {
    for (key, entry) in let_go(owner) {
        match key {
            Key::File(path) => {
                cx.remove_asset::<gpui::ImageAssetLoader>(&gpui::Resource::Path(Arc::from(
                    path.as_path(),
                )));
            }
            Key::Embedded(..) => {
                if let Some(image) = &entry.embedded {
                    cx.remove_asset::<EmbeddedDecoder>(&Decode(image.clone()));
                }
            }
        }
        if let Some(image) = entry.image {
            cx.drop_image(image, None);
        }
    }
}

/// Whether some owner holds the in-memory image with this id.
#[cfg(test)]
pub fn holds_image(id: u64) -> bool {
    lock_shown()
        .keys()
        .any(|key| matches!(key, Key::Embedded(held, _) if *held == id))
}

/// Whether a preview is holding the image at `path`.
#[cfg(test)]
pub fn holds(path: &Path) -> bool {
    lock_shown().contains_key(&Key::File(path.to_path_buf()))
}

/// Whether a preview is holding the embedded image `url`.
#[cfg(test)]
pub fn holds_embedded(url: &str) -> bool {
    embedded_entry(url, |_| ()).is_some()
}

/// Whether the embedded image `url` has been decoded to pixels.
#[cfg(test)]
pub fn decoded_embedded(url: &str) -> bool {
    embedded_entry(url, |entry| entry.image.is_some()).unwrap_or(false)
}

/// What tells one version of a file from another without reading it: its
/// size and modified time, and on Unix its inode, which a file replaced by
/// a rename doesn't share, and its change time, which every write sets and
/// nothing can set back, as a modified time can be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<std::time::SystemTime>,
    #[cfg(unix)]
    inode: u64,
    #[cfg(unix)]
    changed: (i64, i64),
}

fn stamp(path: &Path) -> Option<Stamp> {
    let metadata = fs::metadata(path).ok()?;
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt as _;
    Some(Stamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
        #[cfg(unix)]
        inode: metadata.ino(),
        #[cfg(unix)]
        changed: (metadata.ctime(), metadata.ctime_nsec()),
    })
}

/// A framed picture, crossed out, in the muted grey of the app's text: a
/// web image that wasn't loaded. One copy, so it's decoded once.
fn web_placeholder() -> Arc<Image> {
    static PLACEHOLDER: std::sync::LazyLock<Arc<Image>> = std::sync::LazyLock::new(|| {
        let svg = r##"<svg xmlns="http://www.w3.org/2000/svg" width="160" height="96" viewBox="0 0 160 96"><g fill="none" stroke="#7a7f8c" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><rect x="2" y="2" width="156" height="92" rx="10"/><path d="M58 64l14-16 10 10 8-8 12 14"/><circle cx="96" cy="36" r="5"/><path d="M48 80L112 16"/></g></svg>"##;
        Arc::new(Image::from_bytes(ImageFormat::Svg, svg.as_bytes().to_vec()))
    });
    PLACEHOLDER.clone()
}

/// A relative or absolute path in a Markdown image link, as a file: any
/// `?query` or `#fragment` dropped and `%20` and the like decoded.
fn local_image_path(folder: &Path, url: &str) -> PathBuf {
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let path = percent_decode(path);
    let path = Path::new(&path);
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        folder.join(path)
    }
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut ix = 0;
    while ix < bytes.len() {
        let hex = |b: u8| (b as char).to_digit(16);
        if bytes[ix] == b'%'
            && let (Some(high), Some(low)) = (
                bytes.get(ix + 1).copied().and_then(hex),
                bytes.get(ix + 2).copied().and_then(hex),
            )
        {
            out.push((high * 16 + low) as u8);
            ix += 3;
        } else {
            out.push(bytes[ix]);
            ix += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn data_url_image(url: &str) -> Option<Arc<Image>> {
    let data_url = data_url::DataUrl::process(url).ok()?;
    let mime = data_url.mime_type();
    let format = ImageFormat::from_mime_type(&format!("{}/{}", mime.type_, mime.subtype))?;
    let (bytes, _) = data_url.decode_to_vec().ok()?;
    Some(Arc::new(Image::from_bytes(format, bytes)))
}

/// A valid PNG of `width` × `height` pixels, for tests.
#[cfg(test)]
pub fn test_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    image::RgbaImage::from_pixel(width, height, image::Rgba([255, 96, 0, 255]))
        .write_to(&mut Cursor::new(&mut bytes), image::ImageFormat::Png)
        .unwrap();
    // It decodes whole, not only its header.
    image::load_from_memory(&bytes).unwrap();
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_images_and_previews_by_extension() {
        assert_eq!(
            image_format(Path::new("a/Logo.PNG")),
            Some(ImageFormat::Png)
        );
        assert_eq!(
            image_format(Path::new("photo.jpeg")),
            Some(ImageFormat::Jpeg)
        );
        assert_eq!(image_format(Path::new("icon.svg")), None);
        assert_eq!(image_format(Path::new("README")), None);
        assert_eq!(Kind::of(Path::new("README.md")), Some(Kind::Markdown));
        assert_eq!(Kind::of(Path::new("icon.SVG")), Some(Kind::Svg));
        assert_eq!(Kind::of(Path::new("main.rs")), None);
    }

    #[test]
    fn reads_an_image_and_its_size() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("dot.png");
        let png = test_png(1, 1);
        fs::write(&path, &png).unwrap();
        let file = read_image(&path, ImageFormat::Png).unwrap().unwrap();
        assert_eq!(file.size, Some((1, 1)));
        assert_eq!(
            file.describe(),
            format!("PNG · 1 × 1 · {} bytes", png.len())
        );
        assert!(
            read_image(&dir.path().join("gone.png"), ImageFormat::Png)
                .unwrap()
                .is_none()
        );
    }

    /// A file rewritten with other bytes of the same length, its modified
    /// time put back, still counts as changed; one left alone doesn't.
    #[test]
    fn a_changed_image_is_noticed_without_reading_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("icon.svg");
        let owner = 1;
        assert!(drawn(&path, owner).is_none(), "not there, first look");
        fs::write(&path, "<svg>a</svg>").unwrap();
        assert!(drawn(&path, owner).is_some(), "made since");
        assert!(drawn(&path, owner).is_none());
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&path, "<svg>b</svg>").unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), modified);
        if cfg!(unix) {
            assert!(
                drawn(&path, owner).is_some(),
                "same size and time, other bytes"
            );
        }
        assert!(drawn(&path, owner).is_none());
        let_go(owner);
    }

    /// Base64 for a `data:` URL, for tests.
    fn data_url_base64(bytes: &[u8]) -> String {
        const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in bytes.chunks(3) {
            let b = [
                chunk[0],
                *chunk.get(1).unwrap_or(&0),
                *chunk.get(2).unwrap_or(&0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            for i in 0..4 {
                if i <= chunk.len() {
                    out.push(ALPHABET[(n >> (18 - 6 * i) & 63) as usize] as char);
                } else {
                    out.push('=');
                }
            }
        }
        out
    }

    /// An image is let go once the last preview drawing it is.
    #[test]
    fn images_are_let_go_with_the_last_preview() {
        let dir = tempfile::tempdir().unwrap();
        let (shared, own) = (dir.path().join("shared.png"), dir.path().join("own.png"));
        let (first, second) = (101, 102);
        drawn(&shared, first);
        drawn(&shared, second);
        drawn(&own, first);
        let gone: Vec<Key> = let_go(first).into_iter().map(|(key, _)| key).collect();
        assert_eq!(gone, [Key::File(own.clone())]);
        assert!(holds(&shared));
        let gone: Vec<Key> = let_go(second).into_iter().map(|(key, _)| key).collect();
        assert_eq!(gone, [Key::File(shared.clone())]);
        assert!(!holds(&shared) && !holds(&own));

        // An embedded image too, decoded from its URL once.
        let url = format!("data:image/png;base64,{}", data_url_base64(&test_png(1, 1)));
        let third = 103;
        assert!(embedded_image(&url, third).is_some());
        assert!(embedded_image(&url, third).is_some());
        let gone: Vec<Key> = let_go(third).into_iter().map(|(key, _)| key).collect();
        assert!(matches!(gone.as_slice(), [Key::Embedded(..)]), "{gone:?}");

        // Two URLs holding the same image, told apart by a fragment, are
        // one image: it's let go with the last preview drawing either.
        let (fourth, fifth) = (104, 105);
        let (a, b) = (format!("{url}#a"), format!("{url}#b"));
        assert!(embedded_image(&a, fourth).is_some());
        assert!(embedded_image(&b, fifth).is_some());
        assert!(let_go(fourth).is_empty(), "the other still draws it");
        assert!(holds_embedded(&a) && holds_embedded(&b));
        let gone: Vec<Key> = let_go(fifth).into_iter().map(|(key, _)| key).collect();
        assert!(matches!(gone.as_slice(), [Key::Embedded(..)]), "{gone:?}");
        assert!(!holds_embedded(&a) && !holds_embedded(&b));

        // The same bytes said to be a JPEG and a PNG are two images, to
        // the tracking and to the decoder's cache alike.
        let png = test_png(1, 1);
        let base64 = data_url_base64(&png);
        let (as_jpeg, as_png) = (
            format!("data:image/jpeg;base64,{base64}"),
            format!("data:image/png;base64,{base64}"),
        );
        let (sixth, seventh) = (106, 107);
        assert!(embedded_image(&as_jpeg, sixth).is_some());
        assert!(embedded_image(&as_png, seventh).is_some());
        let gone: Vec<Key> = let_go(sixth).into_iter().map(|(key, _)| key).collect();
        assert!(
            matches!(gone.as_slice(), [Key::Embedded(_, ImageFormat::Jpeg)]),
            "{gone:?}"
        );
        assert!(holds_embedded(&as_png), "the PNG is the other preview's");
        let decode_hash = |format| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            Decode(Arc::new(Image::from_bytes(format, png.clone()))).hash(&mut hasher);
            hasher.finish()
        };
        assert_ne!(
            decode_hash(ImageFormat::Jpeg),
            decode_hash(ImageFormat::Png)
        );
        let_go(seventh);
    }

    #[test]
    fn markdown_images_resolve_beside_the_file() {
        let folder = Path::new("/repo/docs");
        assert_eq!(
            local_image_path(folder, "shots/my%20shot.png?raw=1#top"),
            PathBuf::from("/repo/docs/shots/my shot.png")
        );
        assert_eq!(
            local_image_path(folder, "../assets/logo.png"),
            PathBuf::from("/repo/docs/../assets/logo.png")
        );
        // Not fetched: the placeholder.
        assert!(matches!(
            markdown_image(folder, 0, &SharedUri::from("https://example.com/a.png")),
            ImageSource::Image(image) if Arc::ptr_eq(&image, &web_placeholder())
        ));
        assert!(matches!(
            markdown_image(
                folder,
                0,
                &SharedUri::from("data:image/png;base64,iVBORw0KGgo=")
            ),
            ImageSource::Custom(_)
        ));
        let_go(0);
        assert!(matches!(
            markdown_image(folder, 0, &SharedUri::from("shot.png")),
            ImageSource::Custom(_)
        ));
    }
}
