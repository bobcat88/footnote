//! `prose-lint.toml`: the user's file, then the repository's `.prose-lint.toml`; command-line flags win over both.

use crate::rulefile::{SCHEMA, sanitize};
use crate::toml::{self, Value};
use std::path::{Component, Path, PathBuf};

const MAX_BYTES: u64 = 256 * 1024;

#[derive(Debug, Default)]
pub struct Settings {
    pub profile: Option<String>,
    pub max_words: Option<usize>,
    pub disable: Vec<String>,
    pub packs: Vec<PathBuf>,
}

/// Read a config or rule pack: a regular file of at most 256 KiB.
pub fn read_small(path: &Path) -> Result<String, String> {
    let fail = |what: String| format!("{}: {what}", sanitize(&path.display().to_string()));
    let meta = std::fs::metadata(path).map_err(|e| fail(e.to_string()))?;
    if !meta.is_file() || meta.len() > MAX_BYTES {
        return Err(fail("not a file of at most 256 KiB".to_owned()));
    }
    std::fs::read_to_string(path).map_err(|e| fail(e.to_string()))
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
    for dir in start.ancestors() {
        let file = dir.join(".prose-lint.toml");
        if file.is_file() {
            return Some(file);
        }
        if dir.join(".git").exists() {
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
                    let folder = path.parent().unwrap_or(Path::new("."));
                    for pack in packs {
                        let inside = Path::new(pack)
                            .components()
                            .all(|c| matches!(c, Component::Normal(_) | Component::CurDir));
                        if from_repository && !inside {
                            return Err(fail("a pack path must stay in the repository".to_owned()));
                        }
                        self.packs.push(folder.join(pack));
                    }
                }
                _ => return Err(fail(format!("unknown key or type `{}`", sanitize(key)))),
            }
        }
        Ok(())
    }
}
