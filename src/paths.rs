//! How the app shows a path to people. Every label and message that names a
//! path goes through [`display`], so they all read the same way and a change
//! here changes them all.

use std::path::{MAIN_SEPARATOR, Path};

/// A path in full, with the home folder as `~` where shells write it that
/// way (not on Windows): `~/heatblast/workspaces/app/feat`. A path that has to work
/// somewhere else, such as one put on the clipboard, uses the real path.
pub fn display(path: &Path) -> String {
    display_from(path, dirs::home_dir().as_deref())
}

#[expect(clippy::disallowed_methods, reason = "the one place that may")]
fn display_from(path: &Path, home: Option<&Path>) -> String {
    if cfg!(unix)
        && let Some(rest) = home.and_then(|home| path.strip_prefix(home).ok())
    {
        return if rest.as_os_str().is_empty() {
            "~".into()
        } else {
            format!("~{MAIN_SEPARATOR}{}", rest.display())
        };
    }
    path.display().to_string()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn writes_home_as_a_tilde() {
        let home = Some(Path::new("/Users/me"));
        let show = |path: &str| display_from(Path::new(path), home);
        assert_eq!(
            show("/Users/me/heatblast/workspaces/app/feat"),
            "~/heatblast/workspaces/app/feat"
        );
        assert_eq!(show("/Users/me"), "~");
        // Only whole folder names count: /Users/mel isn't inside /Users/me.
        assert_eq!(show("/Users/mel/app"), "/Users/mel/app");
        assert_eq!(show("/tmp/app"), "/tmp/app");
        assert_eq!(
            display_from(Path::new("/Users/me/app"), None),
            "/Users/me/app"
        );
    }
}
