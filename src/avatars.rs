//! The picture of a GitHub owner, shown above their projects in the sidebar
//! so work and personal ones tell apart at a glance, or else its initials.
//!
//! Besides updates, the picture is the only thing Heatblast itself gets from
//! the web. It's downloaded once per owner, not per project, and kept on disk for
//! [`KEPT_FOR`]. GitHub is sent the owner's name, which its public pages
//! are found by, and nothing about the repository or who's asking. Whatever
//! goes wrong, the older picture or the initials show, and nothing is said.

use std::fs;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use gpui::RenderImage;
use unicode_segmentation::UnicodeSegmentation as _;

use crate::git;

/// How long a picture is used before it's downloaded again. They rarely
/// change.
const KEPT_FOR: Duration = Duration::from_secs(7 * 24 * 60 * 60);
/// The size asked for, in pixels: enough for a sidebar row on any screen.
const PIXELS: u32 = 64;
/// Far more than a picture that size takes.
const MAX_BYTES: u64 = 1024 * 1024;
/// GitHub may send one bigger than asked for, but not past this.
const MAX_PIXELS: u32 = 2048;
const TIMEOUT: Duration = Duration::from_secs(20);
/// SSH only reads its config, which takes milliseconds.
const SSH_TIMEOUT: Duration = Duration::from_secs(5);

/// Where pictures are kept: a folder the system may empty, as they can be
/// downloaded again.
pub fn folder() -> Option<PathBuf> {
    Some(dirs::cache_dir()?.join("heatblast").join("avatars"))
}

/// The user or organisation a GitHub address belongs to, as it's written
/// there: `Acme` for `git@github.com:Acme/app.git`. GitHub ignores case, so
/// compare them that way. `None` for anywhere else.
///
/// Someone with two accounts gives GitHub a second name in their SSH config,
/// as in `git@github-work:acme/app`. `ssh_host` says what such a name stands
/// for (see [`ssh_host`]); it's only asked about SSH addresses that don't
/// say GitHub themselves.
pub fn github_owner(url: &str, ssh_host: impl Fn(&str) -> Option<String>) -> Option<String> {
    let url = url.trim();
    let (ssh, (host, path)) = match url.split_once("://") {
        Some((scheme, rest)) => (
            ["ssh", "git+ssh", "ssh+git"].contains(&scheme),
            rest.split_once('/')?,
        ),
        // As SSH has it: `git@github.com:acme/app`.
        None => (true, url.split_once(':')?),
    };
    // Without a user name, a password or token, or a port.
    let host = host.rsplit('@').next()?.split(':').next()?;
    let is_github = |host: &str| {
        ["github.com", "www.github.com", "ssh.github.com"]
            .iter()
            .any(|github| host.eq_ignore_ascii_case(github))
    };
    if !is_github(host) && !(ssh && ssh_host(host).is_some_and(|host| is_github(&host))) {
        return None;
    }
    let (owner, repo) = path.trim_start_matches('/').split_once('/')?;
    // It goes in an address and a file name, so only what GitHub allows.
    let valid = (1..=100).contains(&owner.len())
        && owner
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    (valid && !repo.is_empty()).then(|| owner.to_string())
}

/// The server `name` stands for in the user's SSH config, or `name` itself
/// if it isn't in there. SSH works it out, as the config can include other
/// files and match by pattern. It only prints it, and connects to nothing.
pub fn ssh_host(name: &str) -> Option<String> {
    ssh_host_from(&mut Command::new("ssh"), name)
}

fn ssh_host_from(ssh: &mut Command, name: &str) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        ssh.creation_flags(CREATE_NO_WINDOW);
    }
    // After `--`, a name can't be taken for an option.
    let output = git::execute(ssh.args(["-G", "--", name]), None, SSH_TIMEOUT).ok()?;
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .find_map(|line| line.strip_prefix("hostname "))
        .map(|host| host.trim().to_string())
}

/// Downloads `owner`'s picture, as GitHub sends it.
pub fn download(owner: &str) -> Result<Vec<u8>> {
    #[expect(
        deprecated,
        reason = "ring has no post-quantum encryption, which a public picture doesn't need; \
                  aws-lc, which has, needs CMake to build"
    )]
    static AGENT: LazyLock<ureq::Agent> = LazyLock::new(|| {
        let tls = ureq::tls::TlsConfig::builder()
            // The system's certificates, so it works behind a company's
            // proxy, as the browser does.
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .unversioned_rustls_crypto_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .build();
        ureq::Agent::config_builder()
            .tls_config(tls)
            .https_only(true)
            .max_redirects(3)
            .timeout_global(Some(TIMEOUT))
            .build()
            .into()
    });
    let mut response = AGENT
        .get(format!("https://github.com/{owner}.png?size={PIXELS}"))
        .call()?;
    let bytes = response
        .body_mut()
        .with_config()
        .limit(MAX_BYTES)
        .read_to_vec()?;
    Ok(bytes)
}

/// The picture in `bytes`, ready to draw: the first frame of one that
/// moves, and no bigger than it needs to be.
fn decode(bytes: &[u8]) -> Result<Arc<RenderImage>> {
    let mut reader = image::ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_PIXELS);
    limits.max_image_height = Some(MAX_PIXELS);
    reader.limits(limits);
    let mut picture = reader.decode()?;
    ensure!(picture.width() > 0 && picture.height() > 0, "it's empty");
    if picture.width() > PIXELS || picture.height() > PIXELS {
        picture = picture.thumbnail(PIXELS, PIXELS);
    }
    let mut pixels = picture.into_rgba8();
    // GPUI draws blue first.
    for pixel in pixels.pixels_mut() {
        pixel.0.swap(0, 2);
    }
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

fn file(folder: &Path, owner: &str) -> PathBuf {
    // Windows has names no file can have, such as `con`, which the prefix
    // avoids.
    folder.join(format!("github-{owner}"))
}

/// The picture kept for `owner`, and whether it's still recent.
pub fn kept(folder: &Path, owner: &str) -> Option<(Arc<RenderImage>, bool)> {
    let path = file(folder, owner);
    let picture = decode(&fs::read(&path).ok()?).ok()?;
    let recent = fs::metadata(&path)
        .and_then(|info| info.modified())
        // A time still to come, from a clock since put right, isn't recent.
        .is_ok_and(|at| at.elapsed().is_ok_and(|age| age < KEPT_FOR));
    Some((picture, recent))
}

/// Gets `owner`'s picture with `download`, and keeps it if it is one.
pub fn renew(
    folder: &Path,
    owner: &str,
    download: impl Fn(&str) -> Result<Vec<u8>>,
) -> Result<Arc<RenderImage>> {
    let bytes = download(owner)?;
    let picture = decode(&bytes).context("not a picture")?;
    // One that can't be kept can still be shown.
    if let Err(error) = fs::create_dir_all(folder)
        .map_err(Into::into)
        .and_then(|()| crate::safe_write::write(&file(folder, owner), &bytes, None))
    {
        log::warn!("couldn't keep the picture of {owner}: {error:#}");
    }
    Ok(picture)
}

/// One or two letters for a name: the first of its first two words,
/// `MA` for `my-app` and `myApp`, or of its only one.
pub fn initials(name: &str) -> String {
    let mut found = String::new();
    let mut words = 0;
    let mut before = None;
    for letter in name.graphemes(true) {
        let Some(c) = letter.chars().next().filter(|c| c.is_alphanumeric()) else {
            before = None;
            continue;
        };
        let starts = before.is_none_or(|b: char| b.is_lowercase() && c.is_uppercase());
        before = Some(c);
        if starts {
            found.push_str(&letter.to_uppercase());
            words += 1;
            if words == 2 {
                break;
            }
        }
    }
    if found.is_empty() {
        found.push('?');
    }
    found
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use std::time::SystemTime;

    /// A picture of one colour, as a PNG.
    pub fn png(size: u32) -> Vec<u8> {
        let mut bytes = Cursor::new(Vec::new());
        image::RgbaImage::from_pixel(size, size, image::Rgba([200, 100, 50, 255]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    #[test]
    fn the_owner_is_read_from_any_github_address() {
        for url in [
            "https://github.com/Acme-Inc/app.git",
            "https://github.com/acme-inc/app",
            "https://me:secret@github.com/acme-inc/app.git",
            "git@github.com:acme-inc/app.git",
            "github.com:acme-inc/app",
            "ssh://git@github.com/acme-inc/app.git",
            "ssh://git@ssh.github.com:443/acme-inc/app.git",
            "git://GitHub.com/acme-inc/app/\n",
        ] {
            assert_eq!(
                github_owner(url, |_| None)
                    .map(|o| o.to_lowercase())
                    .as_deref(),
                Some("acme-inc"),
                "{url}"
            );
        }
        for url in [
            "",
            "/srv/git/app.git",
            "../app",
            "https://gitlab.com/acme/app",
            "https://github.com.example.org/acme/app",
            "https://example.org/github.com/acme/app",
            "https://github.com/acme",
            "https://github.com/acme/",
            "https://github.com/../app",
            "git@github.com:a?b/app",
            "file:///github.com/acme/app",
        ] {
            assert_eq!(github_owner(url, |_| None), None, "{url}");
        }
    }

    /// As someone with a work and a personal account has it.
    #[test]
    fn a_name_from_the_ssh_config_is_looked_up() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config");
        fs::write(
            &config,
            "Host github-work\n HostName github.com\nHost github-ish\n HostName gitlab.com\n",
        )
        .unwrap();
        let owner = |url: &str| {
            github_owner(url, |name| {
                ssh_host_from(Command::new("ssh").arg("-F").arg(&config), name)
            })
        };
        for url in [
            "git@github-work:Acme-Inc/app.git",
            "github-work:acme-inc/app",
            "ssh://git@github-work/acme-inc/app.git",
        ] {
            assert_eq!(
                owner(url).map(|o| o.to_lowercase()).as_deref(),
                Some("acme-inc"),
                "{url}"
            );
        }
        for url in [
            // Whatever it's called, it's where it leads that counts.
            "git@github-ish:acme/app.git",
            "git@unknown:acme/app.git",
            "git@-Fnone:acme/app.git",
            // Only SSH reads that config.
            "https://github-work/acme/app.git",
        ] {
            assert_eq!(owner(url), None, "{url}");
        }
    }

    #[test]
    fn a_picture_is_kept_for_a_week() {
        let dir = tempfile::tempdir().unwrap();
        // Made when it's first needed.
        let folder = dir.path().join("avatars");
        assert!(kept(&folder, "acme").is_none());
        let picture = renew(&folder, "acme", |_| Ok(png(200))).unwrap();
        assert_eq!(picture.size(0).width.0, 64, "no bigger than needed");
        // Blue first.
        assert_eq!(&picture.as_bytes(0).unwrap()[..4], [50, 100, 200, 255]);
        assert!(kept(&folder, "acme").unwrap().1);

        let aged = |days: u64| {
            let at = SystemTime::now() - Duration::from_secs(days * 24 * 60 * 60);
            let file = fs::File::options()
                .write(true)
                .open(file(&folder, "acme"))
                .unwrap();
            file.set_modified(at).unwrap();
        };
        aged(6);
        assert!(kept(&folder, "acme").unwrap().1);
        aged(8);
        assert!(!kept(&folder, "acme").unwrap().1, "old, but still there");

        // A page saying something's wrong doesn't replace it.
        assert!(renew(&folder, "acme", |_| Ok(b"<html>".to_vec())).is_err());
        assert!(renew(&folder, "acme", |_| anyhow::bail!("offline")).is_err());
        assert!(kept(&folder, "acme").is_some());
        // Nor does something damaged count as one.
        fs::write(file(&folder, "acme"), "cut sh").unwrap();
        assert!(kept(&folder, "acme").is_none());
    }

    #[test]
    fn initials_are_of_the_first_two_words() {
        for (name, expected) in [
            ("heatblast", "H"),
            ("my-app", "MA"),
            ("my_big.app", "MB"),
            ("myApp", "MA"),
            ("API", "A"),
            (".dotfiles", "D"),
            ("3d-viewer", "3V"),
            ("élan vital", "ÉV"),
            ("--", "?"),
        ] {
            assert_eq!(initials(name), expected, "{name}");
        }
    }

    /// `cargo test a_real_picture -- --ignored`: asks GitHub.
    #[test]
    #[ignore = "uses the network"]
    fn a_real_picture_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        renew(dir.path(), "github", download).unwrap();
        assert!(kept(dir.path(), "github").unwrap().1);
        assert!(download("no-such-owner--").is_err());
    }
}
