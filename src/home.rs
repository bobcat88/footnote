//! The user's home directory, chosen per platform (#351).
//!
//! On Windows `USERPROFILE` comes first, then `HOME`. Elsewhere only `HOME` counts: under WSL a forwarded
//! `USERPROFILE` (e.g. `/mnt/c/Users/x`) would otherwise point Linux code at the Windows profile.
use std::ffi::OsStr;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// Pure choice between the two variables, so it can be tested without touching the process environment.
pub fn pick_home(
    home: Option<OsString>,
    userprofile: Option<OsString>,
    windows: bool,
) -> Option<PathBuf> {
    let home = home.filter(|v| !v.is_empty());
    let userprofile = userprofile.filter(|v| !v.is_empty());
    let chosen = if windows { userprofile.or(home) } else { home };
    chosen.map(PathBuf::from)
}

/// The home directory of the current user, if the environment names one.
pub fn home_dir() -> Option<PathBuf> {
    pick_home(
        std::env::var_os("HOME"),
        std::env::var_os("USERPROFILE"),
        cfg!(windows),
    )
}

/// Canonical form of `raw` when it resolves (symlinks and `..` followed) to a place inside `home`; `None` otherwise.
/// Keeps GEMINI_HOME-style overrides from escaping the home directory.
pub(crate) fn canonical_subdir_of_home(raw: &OsStr, home: &Path) -> Option<PathBuf> {
    let canon_home = home.canonicalize().ok()?;
    let canon_dir = Path::new(raw).canonicalize().ok()?;
    canon_dir.starts_with(&canon_home).then_some(canon_dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn os(s: &str) -> Option<OsString> {
        Some(OsString::from(s))
    }

    #[test]
    fn unix_prefers_home_over_forwarded_userprofile() {
        assert_eq!(
            pick_home(os("/home/x"), os("/mnt/c/Users/x"), false),
            Some(PathBuf::from("/home/x"))
        );
    }

    #[test]
    fn unix_ignores_userprofile_when_home_missing() {
        assert_eq!(pick_home(None, os("/mnt/c/Users/x"), false), None);
    }

    #[test]
    fn windows_keeps_userprofile_first_then_home() {
        assert_eq!(
            pick_home(os("C:/msys/home/x"), os("C:/Users/x"), true),
            Some(PathBuf::from("C:/Users/x"))
        );
        assert_eq!(
            pick_home(os("C:/msys/home/x"), None, true),
            Some(PathBuf::from("C:/msys/home/x"))
        );
    }

    #[test]
    fn nothing_set_gives_none() {
        assert_eq!(pick_home(None, None, true), None);
        assert_eq!(pick_home(None, None, false), None);
    }

    #[test]
    fn empty_env_is_ignored() {
        assert_eq!(pick_home(os(""), None, false), None);
        assert_eq!(pick_home(os(""), os(""), true), None);
        assert_eq!(
            pick_home(os("C:/msys/home/x"), os(""), true),
            Some(PathBuf::from("C:/msys/home/x"))
        );
    }
}
