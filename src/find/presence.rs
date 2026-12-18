use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct Presence {
    roots: std::collections::HashMap<PathBuf, bool>,
    mounts: std::collections::HashMap<PathBuf, bool>,
}

impl Presence {
    pub(super) fn of(&mut self, p: &Path) -> Option<bool> {
        if !p.is_absolute() {
            return None;
        }
        let root = volume_root(p)?;
        if !*self
            .roots
            .entry(root)
            .or_insert_with_key(|r| r.try_exists().unwrap_or(false))
        {
            return None;
        }
        match p.try_exists() {
            Ok(true) => Some(true),
            Ok(false) => {
                let away = mount_dir(p).is_some_and(|dir| {
                    *self.mounts.entry(dir).or_insert_with_key(|d| mount_away(d))
                });
                (!away).then_some(false)
            }
            Err(_) => None,
        }
    }
}

/// The drive or share a path lives on (`E:\`, `\\server\share\`, `/`), or `None` for a relative path.
pub(super) fn volume_root(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let root: PathBuf = p
        .components()
        .take_while(|c| matches!(c, Component::Prefix(_) | Component::RootDir))
        .collect();
    (!root.as_os_str().is_empty()).then_some(root)
}

/// The folder a removable or Windows drive is mounted on: `/mnt/<x>` (WSL's drives), `/media/<user>/<label>`,
/// `/run/media/<user>/<label>`, `/Volumes/<label>`; `None` elsewhere, or for that folder itself.
#[cfg(unix)]
pub(super) fn mount_dir(p: &Path) -> Option<PathBuf> {
    use std::path::Component;
    let parts: Vec<Component> = p.components().collect();
    let name = |i: usize| parts.get(i).and_then(|c| c.as_os_str().to_str());
    if parts.first() != Some(&Component::RootDir) {
        return None;
    }
    let depth = match (name(1), name(2)) {
        (Some("mnt" | "Volumes"), _) => 3,
        (Some("media"), _) => 4,
        (Some("run"), Some("media")) => 5,
        _ => return None,
    };
    (parts.len() > depth).then(|| parts[..depth].iter().collect())
}

#[cfg(not(unix))]
pub(super) fn mount_dir(_: &Path) -> Option<PathBuf> {
    None
}

/// Whether a removable mount folder has no medium: gone, unreadable, or no longer a mount point (same device as its
/// parent).
#[cfg(unix)]
pub(super) fn mount_away(dir: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let parent = dir.parent().map(std::fs::metadata);
    match (std::fs::metadata(dir), parent) {
        (Ok(m), Some(Ok(up))) => m.dev() == up.dev(),
        _ => true,
    }
}

#[cfg(not(unix))]
pub(super) fn mount_away(_: &Path) -> bool {
    false
}
