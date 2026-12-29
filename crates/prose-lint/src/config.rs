//! `prose-lint.toml`: the user's file, then the repository's `.prose-lint.toml`; command-line flags win over both.

use crate::rulefile::{SCHEMA, sanitize};
use crate::toml::{self, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Component, Path, PathBuf};

const MAX_BYTES: u64 = 256 * 1024;

#[cfg(windows)]
const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;

#[derive(Debug, Default)]
pub struct Settings {
    pub profile: Option<String>,
    pub max_words: Option<usize>,
    pub disable: Vec<String>,
    pub packs: Vec<PathBuf>,
}

/// Read a regular file of at most `max` bytes without a separate path metadata check.
pub(crate) fn read_bounded(path: &Path, max: u64, too_large: &str) -> Result<Vec<u8>, String> {
    let fail = |what: String| format!("{}: {what}", sanitize(&path.display().to_string()));
    let file = File::open(path).map_err(|e| fail(e.to_string()))?;
    if !file.metadata().map_err(|e| fail(e.to_string()))?.is_file() {
        return Err(fail("not a regular file".to_owned()));
    }
    let mut bytes = Vec::new();
    file.take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| fail(e.to_string()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > max {
        return Err(fail(too_large.to_owned()));
    }
    Ok(bytes)
}

/// Read a config or rule pack: a regular file of at most 256 KiB.
pub fn read_small(path: &Path) -> Result<String, String> {
    let fail = |what: String| format!("{}: {what}", sanitize(&path.display().to_string()));
    let bytes = read_bounded(path, MAX_BYTES, "not a file of at most 256 KiB")?;
    String::from_utf8(bytes).map_err(|e| fail(e.to_string()))
}

fn is_link_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_type().is_symlink() || meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

/// Verify a repository pack path stays inside `folder`, traverses no symlinks or reparse points,
/// and ends at a regular file.
fn check_repo_pack(folder: &Path, pack: &Path) -> Result<PathBuf, String> {
    let mut parts = Vec::new();
    for component in pack.components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => parts.push(part),
            _ => return Err("a pack path must stay in the repository".to_owned()),
        }
    }
    if parts.is_empty() {
        return Err("a pack path must be a regular file".to_owned());
    }
    let mut cur = folder.to_path_buf();
    for (i, part) in parts.iter().enumerate() {
        cur.push(part);
        let meta = fs::symlink_metadata(&cur).map_err(|e| {
            format!(
                "a pack path cannot be inspected: {}",
                sanitize(&e.to_string())
            )
        })?;
        if is_link_or_reparse(&meta) {
            return Err("a pack path must not use symlinks or reparse points".to_owned());
        }
        let is_leaf = i + 1 == parts.len();
        if is_leaf {
            if !meta.is_file() {
                return Err("a pack path must be a regular file".to_owned());
            }
        } else if !meta.is_dir() {
            return Err("a pack path parent is not a directory".to_owned());
        }
    }
    Ok(cur)
}

fn env_dir(name: &str) -> Option<PathBuf> {
    std::env::var_os(name)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// `%APPDATA%` on Windows; `$XDG_CONFIG_HOME`, else `$HOME/.config`, elsewhere.
pub fn user_config() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        env_dir("APPDATA")
    } else {
        env_dir("XDG_CONFIG_HOME").or_else(|| env_dir("HOME").map(|h| h.join(".config")))
    };
    base.map(|b| b.join("footnote").join("prose-lint.toml"))
}

/// The nearest `.prose-lint.toml` from `start` up to the repository root.
pub fn repo_config(start: &Path) -> Option<PathBuf> {
    let root = start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(start);
    for dir in start.ancestors() {
        let file = dir.join(".prose-lint.toml");
        if let Ok(meta) = fs::symlink_metadata(&file) {
            if is_link_or_reparse(&meta) {
                return None;
            }
            if meta.is_file() {
                return Some(file);
            }
        }
        if dir == root {
            break;
        }
    }
    None
}

impl Settings {
    /// Apply one config file over what is already set. A repository's file may only name packs inside its folder.
    pub fn apply(&mut self, path: &Path, from_repository: bool) -> Result<(), String> {
        let fail = |what: String| format!("{}: {what}", sanitize(&path.display().to_string()));
        let doc = toml::parse(&read_small(path)?).map_err(|e| fail(sanitize(&e)))?;
        if doc.root.get("schema") != Some(&Value::Int(SCHEMA)) {
            return Err(fail(format!("needs `schema = {SCHEMA}`")));
        }
        if !doc.tables.is_empty() {
            return Err(fail("tables belong in a rule pack".to_owned()));
        }
        for (key, value) in &doc.root.entries {
            match (key.as_str(), value) {
                ("schema", _) => {}
                ("profile", Value::Str(s)) => self.profile = Some(s.clone()),
                ("max_words", Value::Int(n)) => {
                    let n = usize::try_from(*n).map_err(|_| fail("bad `max_words`".to_owned()))?;
                    self.max_words = Some(n);
                }
                ("disable", Value::List(ids)) => self.disable.extend(ids.iter().cloned()),
                ("packs", Value::List(packs)) => {
                    let folder = path
                        .parent()
                        .filter(|p| !p.as_os_str().is_empty())
                        .unwrap_or(Path::new("."));
                    for pack in packs {
                        let resolved = if from_repository {
                            check_repo_pack(folder, Path::new(pack)).map_err(fail)?
                        } else {
                            folder.join(pack)
                        };
                        self.packs.push(resolved);
                    }
                }
                _ => return Err(fail(format!("unknown key or type `{}`", sanitize(key)))),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::{MAX_BYTES, Settings, read_small, repo_config};
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "footnote-prose-lint-cfg-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SAMPLE_PACK: &str = r#"schema = 1
name = "sample"
[[rule]]
id = "S1-sample"
verb = "cut"
message = "Avoid circle back."
phrases = ["circle back"]
positive = ["We circle back tomorrow."]
negative = ["We review tomorrow."]
"#;

    #[test]
    fn normal_repo_pack_loads() {
        let dir = TempDir::new("normal");
        let packs_dir = dir.0.join("packs");
        fs::create_dir_all(&packs_dir).unwrap();
        let pack_path = packs_dir.join("sample.toml");
        fs::write(&pack_path, SAMPLE_PACK).unwrap();
        let cfg = dir.0.join(".prose-lint.toml");
        fs::write(&cfg, "schema = 1\npacks = [\"./packs/sample.toml\"]\n").unwrap();

        let mut settings = Settings::default();
        settings.apply(&cfg, true).unwrap();
        assert_eq!(settings.packs, vec![pack_path]);
        let loaded = crate::load_pack(&settings.packs[0]).unwrap();
        assert_eq!(loaded.name, "sample");
        assert_eq!(loaded.rules.len(), 1);
    }

    #[test]
    fn repo_pack_rejects_traversal_and_directory_leaf() {
        let dir = TempDir::new("bad-path");
        let sub = dir.0.join("packs");
        fs::create_dir_all(&sub).unwrap();

        let cfg = dir.0.join(".prose-lint.toml");
        for bad in ["../escape.toml", "packs", "."] {
            fs::write(&cfg, format!("schema = 1\npacks = [\"{bad}\"]\n")).unwrap();
            let mut settings = Settings::default();
            assert!(
                settings.apply(&cfg, true).is_err(),
                "expected error for {bad}"
            );
        }
    }

    #[test]
    fn repo_pack_rejects_symlink_or_junction_dir() {
        let root = TempDir::new("link-dir");
        let repo = root.0.join("repo");
        let outside = root.0.join("outside");
        fs::create_dir_all(repo.join("packs")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(outside.join("secret.toml"), SAMPLE_PACK).unwrap();

        let link = repo.join("packs").join("escape");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J"])
                .arg(&link)
                .arg(&outside)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed: {status}");
        }

        let cfg = repo.join(".prose-lint.toml");
        fs::write(&cfg, "schema = 1\npacks = [\"packs/escape/secret.toml\"]\n").unwrap();
        let mut settings = Settings::default();
        let err = settings.apply(&cfg, true).unwrap_err();
        assert!(
            err.contains("symlink") || err.contains("reparse"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn repo_pack_rejects_symlink_file() {
        let root = TempDir::new("link-file");
        let repo = root.0.join("repo");
        let outside = root.0.join("outside");
        fs::create_dir_all(repo.join("packs")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let target = outside.join("secret.toml");
        fs::write(&target, SAMPLE_PACK).unwrap();

        let link = repo.join("packs").join("link.toml");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        {
            if let Err(err) = std::os::windows::fs::symlink_file(&target, &link) {
                // Unprivileged Windows accounts without Developer Mode cannot create file symlinks.
                if err.raw_os_error() == Some(1314) {
                    return;
                }
                panic!("symlink_file failed unexpectedly: {err}");
            }
        }

        let cfg = repo.join(".prose-lint.toml");
        fs::write(&cfg, "schema = 1\npacks = [\"packs/link.toml\"]\n").unwrap();
        let mut settings = Settings::default();
        let err = settings.apply(&cfg, true).unwrap_err();
        assert!(
            err.contains("symlink") || err.contains("reparse"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn read_small_bounds_at_max_plus_one() {
        let dir = TempDir::new("cfg-bound");
        let max_len = usize::try_from(MAX_BYTES).unwrap();
        let exact = dir.0.join("exact.toml");
        fs::write(&exact, vec![b'a'; max_len]).unwrap();
        assert_eq!(read_small(&exact).unwrap().len(), max_len);

        let over = dir.0.join("over.toml");
        fs::write(&over, vec![b'a'; max_len + 1]).unwrap();
        let err = read_small(&over).unwrap_err();
        assert!(err.contains("256 KiB"), "unexpected error: {err}");
    }

    #[test]
    fn read_small_rejects_directory() {
        let dir = TempDir::new("cfg-dir");
        let sub = dir.0.join("subdir");
        fs::create_dir(&sub).unwrap();
        assert!(read_small(&sub).is_err());
    }

    #[test]
    fn repo_config_stops_at_start_without_git_ancestor() {
        let root = TempDir::new("no-git");
        let child = root.0.join("child");
        fs::create_dir_all(&child).unwrap();
        fs::write(root.0.join(".prose-lint.toml"), "schema = 1\n").unwrap();

        assert_eq!(repo_config(&child), None);
        let local = child.join(".prose-lint.toml");
        fs::write(&local, "schema = 1\n").unwrap();
        assert_eq!(repo_config(&child), Some(local));

        let repo = root.0.join("repo");
        let sub = repo.join("sub");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&sub).unwrap();
        let repo_cfg = repo.join(".prose-lint.toml");
        fs::write(&repo_cfg, "schema = 1\n").unwrap();
        assert_eq!(repo_config(&sub), Some(repo_cfg));
    }

    #[test]
    fn repo_config_rejects_symlink_file() {
        let root = TempDir::new("cfg-link");
        let repo = root.0.join("repo");
        let outside = root.0.join("outside");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let target = outside.join("config.toml");
        fs::write(&target, "schema = 1\n").unwrap();

        let link = repo.join(".prose-lint.toml");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&target, &link).unwrap();
        #[cfg(windows)]
        {
            if let Err(err) = std::os::windows::fs::symlink_file(&target, &link) {
                if err.raw_os_error() == Some(1314) {
                    return;
                }
                panic!("symlink_file failed unexpectedly: {err}");
            }
        }

        assert_eq!(repo_config(&repo), None);
    }
}
