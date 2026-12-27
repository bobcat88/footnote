use super::{FxHashMap, FxHashSet, SKIP};
use std::path::Path;

#[cfg(test)]
thread_local! {
    /// Test probe: how many times this thread parsed `.footnoteignore`.
    pub(crate) static IGNORE_LOADS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Load `.footnoteignore` rules from `<root>/.footnoteignore` when present.
pub(crate) fn load_footnote_ignore(root: &Path) -> ignore::gitignore::Gitignore {
    #[cfg(test)]
    IGNORE_LOADS.with(|c| c.set(c.get() + 1));
    let mut ig = ignore::gitignore::GitignoreBuilder::new(root);
    let _ = ig.case_insensitive(cfg!(any(windows, target_os = "macos")));
    let ignore_path = root.join(IGNORE_FILE);
    if ignore_path.is_file() && !footnote_core::is_link(&ignore_path) {
        ig.add(ignore_path);
    }
    ig.build()
        .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

/// A folder the parser never reads (`node_modules`, `target`...).
pub(crate) fn is_skipped_dir(name: &str) -> bool {
    SKIP.contains(&name)
}

/// Whether a repo-relative `/` path lives under a dot/skipped folder or matches `.footnoteignore`.
pub(crate) fn is_ignored_rel(ig: &ignore::gitignore::Gitignore, rel: &str) -> bool {
    let mut dirs: Vec<&str> = rel.split('/').collect();
    dirs.pop();
    dirs.iter().any(|d| d.starts_with('.') || SKIP.contains(d))
        || ig.matched_path_or_any_parents(rel, false).is_ignore()
}

/// The project's files, relative with `/`: what git tracks or would track (so `.gitignore` is honoured), or, outside a git
/// repository or without git, ripgrep's parallel `ignore` walker honoring `.gitignore`, dot-folder / `SKIP` pruning,
/// symlink rejection, and deterministic sorted output (#355). Git runs hardened (`footnote_core::git_command`): the
/// repository's own `core.fsmonitor` never starts a program.
pub(crate) fn candidates(root: &Path) -> Vec<String> {
    let mut files = listed(root);
    // The same folder rules in and outside git: git lists untracked dot folders like `.claude/worktrees` (copies of the
    // project), and `.footnoteignore` (gitignore syntax) lets a project keep scripts or skills off its code map.
    let ig = load_footnote_ignore(root);
    files.retain(|f| !is_ignored_rel(&ig, f));
    files
}

/// A project's own list of paths to leave off the code map, in `.gitignore` syntax.
pub const IGNORE_FILE: &str = ".footnoteignore";

pub(super) fn safe_repo_file_meta(
    root: &Path,
    rel: &str,
    clean_dirs: &mut FxHashSet<String>,
    bad_dirs: &mut FxHashSet<String>,
) -> Option<(String, std::fs::Metadata)> {
    let norm = crate::read::normalize_rel_path(rel).ok()?;
    let parts: Vec<&str> = norm.split('/').collect();
    let mut cur = root.to_path_buf();
    let mut prefix = String::new();
    for &dir in &parts[..parts.len() - 1] {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(dir);
        cur.push(dir);
        if bad_dirs.contains(&prefix) {
            return None;
        }
        if clean_dirs.contains(&prefix) {
            continue;
        }
        let Ok(meta) = std::fs::symlink_metadata(&cur) else {
            return None;
        };
        if footnote_core::is_link_meta(&meta) || !meta.is_dir() {
            bad_dirs.insert(prefix);
            return None;
        }
        clean_dirs.insert(prefix.clone());
    }
    cur.push(parts[parts.len() - 1]);
    let meta = std::fs::symlink_metadata(&cur).ok()?;
    if footnote_core::is_link_meta(&meta) || !meta.is_file() {
        return None;
    }
    Some((norm, meta))
}

pub(super) fn safe_read_repo_bytes(
    root: &Path,
    canon_root: Option<&Path>,
    rel: &str,
    max_bytes: u64,
    clean_dirs: &mut FxHashSet<String>,
    bad_dirs: &mut FxHashSet<String>,
) -> Option<Vec<u8>> {
    safe_read_repo_file(root, canon_root, rel, max_bytes, clean_dirs, bad_dirs).map(|(b, _)| b)
}

/// `safe_read_repo_bytes` with the file's metadata, taken before the read (a later change shows as a newer stamp).
pub(super) fn safe_read_repo_file(
    root: &Path,
    canon_root: Option<&Path>,
    rel: &str,
    max_bytes: u64,
    clean_dirs: &mut FxHashSet<String>,
    bad_dirs: &mut FxHashSet<String>,
) -> Option<(Vec<u8>, std::fs::Metadata)> {
    use std::io::Read as _;
    let (norm, meta) = safe_repo_file_meta(root, rel, clean_dirs, bad_dirs)?;
    if meta.len() > max_bytes {
        return None;
    }
    let canon_root = canon_root?;
    let path = root.join(&norm);
    let canon_file = std::fs::canonicalize(&path).ok()?;
    if !canon_file.starts_with(canon_root) {
        return None;
    }
    let mut buf = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    std::fs::File::open(&path)
        .ok()?
        .take(max_bytes + 1)
        .read_to_end(&mut buf)
        .ok()?;
    (buf.len() as u64 <= max_bytes).then_some((buf, meta))
}

pub(super) fn listed(root: &Path) -> Vec<String> {
    let git = footnote_core::git_command(root).and_then(|mut cmd| {
        cmd.args(["ls-files", "-co", "--exclude-standard", "-z"])
            .stderr(std::process::Stdio::null())
            .output()
    });
    if let Some(out) = git
        .ok()
        .filter(|o| o.status.success() && !o.stdout.is_empty())
    {
        let mut clean_dirs = FxHashSet::default();
        let mut bad_dirs = FxHashSet::default();
        return out
            .stdout
            .split(|&b| b == 0)
            .filter(|p| !p.is_empty())
            .filter_map(|p| {
                let rel = String::from_utf8_lossy(p);
                safe_repo_file_meta(root, &rel, &mut clean_dirs, &mut bad_dirs)
                    .map(|(norm, _)| norm)
            })
            .collect();
    }
    walk_candidates(root)
}

/// The paths of `rels` (relative, `/`) that a build would list: inside git, what `git ls-files -co --exclude-standard` keeps
/// (`.gitignore` at every level, `.git/info/exclude`); outside git, the `.ignore` and `.gitignore` files the build's walker reads.
pub(crate) fn keep_listed(root: &Path, rels: Vec<String>) -> Vec<String> {
    if rels.is_empty() {
        return rels;
    }
    let mut kept: FxHashSet<String> = FxHashSet::default();
    for chunk in rels.chunks(200) {
        let git = footnote_core::git_command(root).and_then(|mut cmd| {
            cmd.args(["ls-files", "-co", "--exclude-standard", "-z", "--"])
                .args(chunk)
                .stderr(std::process::Stdio::null())
                .output()
        });
        match git.ok().filter(|o| o.status.success()) {
            Some(out) => kept.extend(
                out.stdout
                    .split(|&b| b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| String::from_utf8_lossy(p).replace('\\', "/")),
            ),
            None => {
                let mut cache = FxHashMap::default();
                return rels
                    .into_iter()
                    .filter(|r| !gitignored_outside_git(root, r, &mut cache))
                    .collect();
            }
        }
    }
    rels.into_iter().filter(|r| kept.contains(r)).collect()
}

/// Outside git: whether the build's walker (`walk_candidates`) would leave the file out by an ignore file: `.ignore` or
/// `.gitignore` in any folder from the filesystem root down to the file's, as ripgrep's walker reads them (#420). Per kind the
/// deepest matching rule wins, and an `.ignore` rule beats any `.gitignore` one.
pub(super) fn gitignored_outside_git(
    root: &Path,
    rel: &str,
    cache: &mut FxHashMap<(std::path::PathBuf, &'static str), Option<ignore::gitignore::Gitignore>>,
) -> bool {
    let file = root.join(rel);
    let Some(folder) = file.parent() else {
        return false;
    };
    if !folder.starts_with(root) {
        return false;
    }
    let mut levels: Vec<&Path> = folder
        .ancestors()
        .take_while(|p| p.starts_with(root))
        .collect();
    levels.reverse();
    let (mut by_ignore, mut by_gitignore) = (None, None);
    for dir in levels {
        let Ok(below) = file.strip_prefix(dir) else {
            continue;
        };
        for (name, verdict) in [
            (".ignore", &mut by_ignore),
            (".gitignore", &mut by_gitignore),
        ] {
            let matcher = cache.entry((dir.to_path_buf(), name)).or_insert_with(|| {
                let path = dir.join(name);
                if footnote_core::is_link(&path) || !path.is_file() {
                    return None;
                }
                let mut b = ignore::gitignore::GitignoreBuilder::new(dir);
                b.add(path);
                b.build().ok()
            });
            if let Some(ig) = matcher {
                let m = ig.matched_path_or_any_parents(below, false);
                if m.is_ignore() {
                    *verdict = Some(true);
                } else if m.is_whitelist() {
                    *verdict = Some(false);
                }
            }
        }
    }
    by_ignore.or(by_gitignore).unwrap_or(false)
}

/// Parallel `.gitignore`-aware file walker backed by ripgrep's `ignore` crate (#355).
/// Never follows symlinks/reparse points and returns deterministically sorted relative paths.
pub(crate) fn walk_candidates(root: &Path) -> Vec<String> {
    use ignore::WalkState;
    use std::sync::Mutex;

    let canon_root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut builder = ignore::WalkBuilder::new(root);
    builder
        .hidden(false)
        .follow_links(false)
        .parents(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .require_git(false)
        .filter_entry(move |e| {
            if e.depth() == 0 {
                return true;
            }
            if footnote_core::is_link(e.path()) {
                return false;
            }
            let is_dir = e.file_type().is_some_and(|ft| ft.is_dir());
            if !is_dir {
                return true;
            }
            // A linked worktree of a repo under the root is a duplicate of it (#1147).
            if is_sibling_linked_worktree(e.path(), &canon_root) {
                return false;
            }
            let name = e.file_name().to_string_lossy();
            // Dot folders too: build copies like `.next-qloop-heavy` held most of a 43 MB copy of a Next.js repo (#246).
            !(name.starts_with('.') || SKIP.contains(&name.as_ref()))
        });

    struct Batch<'a> {
        out: &'a Mutex<Vec<String>>,
        local: Vec<String>,
    }
    impl Drop for Batch<'_> {
        fn drop(&mut self) {
            if !self.local.is_empty()
                && let Ok(mut guard) = self.out.lock()
            {
                guard.append(&mut self.local);
            }
        }
    }

    let found: Mutex<Vec<String>> = Mutex::new(Vec::new());
    builder.build_parallel().run(|| {
        let mut batch = Batch {
            out: &found,
            local: Vec::with_capacity(64),
        };
        Box::new(move |entry| {
            if let Ok(e) = entry
                && e.file_type().is_some_and(|ft| ft.is_file())
                && let Ok(stripped) = e.path().strip_prefix(root)
            {
                let rel = stripped.to_string_lossy().replace('\\', "/");
                batch.local.push(rel);
                if batch.local.len() >= 128
                    && let Ok(mut guard) = batch.out.lock()
                {
                    guard.append(&mut batch.local);
                }
            }
            WalkState::Continue
        })
    });
    let mut out = found.into_inner().unwrap_or_default();
    out.sort();
    out
}

/// Whether `dir` is a linked worktree (`git worktree add`) of a repository that itself lies inside `canon_root`: such a
/// folder is a second copy of that repository, so a multi-repo build leaves it out (#1147). Never true for `canon_root`
/// itself (indexing a worktree directly works), nor for a submodule (`.git/modules/`), nor when the main repository is
/// outside `canon_root`. Reads only a regular, non-link `.git` file of at most 4 KiB.
#[must_use]
pub fn is_sibling_linked_worktree(dir: &Path, canon_root: &Path) -> bool {
    use std::io::Read as _;
    let git = dir.join(".git");
    let Ok(meta) = std::fs::symlink_metadata(&git) else {
        return false;
    };
    if !meta.is_file() || footnote_core::is_link_meta(&meta) || meta.len() > 4096 {
        return false;
    }
    if dir == canon_root || std::fs::canonicalize(dir).is_ok_and(|d| d == canon_root) {
        return false;
    }
    let mut buf = Vec::new();
    let read = std::fs::File::open(&git).and_then(|f| f.take(4097).read_to_end(&mut buf));
    if read.is_err() || buf.len() > 4096 {
        return false;
    }
    let text = String::from_utf8_lossy(&buf);
    let Some(target) = text
        .lines()
        .next()
        .and_then(|l| l.trim().strip_prefix("gitdir:"))
        .map(str::trim)
        .filter(|t| !t.is_empty())
    else {
        return false;
    };
    let target = std::path::PathBuf::from(target.replace('\\', "/"));
    let target = if target.is_absolute() {
        target
    } else {
        dir.join(target)
    };
    // `canonicalize` yields a `\\?\` prefix on Windows; the caller's root may be the plain form, so compare plain forms.
    let plain = |p: std::path::PathBuf| match p.to_str().and_then(|s| s.strip_prefix(r"\\?\")) {
        Some(rest) if !rest.starts_with("UNC\\") => std::path::PathBuf::from(rest),
        _ => p,
    };
    let canon_root = plain(canon_root.to_path_buf());
    let Ok(gitdir) = std::fs::canonicalize(target).map(plain) else {
        return false;
    };
    let Some(worktrees) = gitdir.parent() else {
        return false;
    };
    let Some(dot_git) = worktrees.parent() else {
        return false;
    };
    if worktrees.file_name().is_none_or(|n| n != "worktrees")
        || dot_git.file_name().is_none_or(|n| n != ".git")
    {
        return false;
    }
    dot_git
        .parent()
        .is_some_and(|main| main.starts_with(&canon_root))
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_footnote_ignore_case_insensitive_and_skips_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(IGNORE_FILE), "secrets/\n.env\n").unwrap();
        let ig = load_footnote_ignore(root);
        if cfg!(any(windows, target_os = "macos")) {
            assert!(
                ig.matched_path_or_any_parents("SECRETS/key.rs", false)
                    .is_ignore(),
                "expected case-insensitive match for SECRETS/key.rs"
            );
            assert!(
                ig.matched_path_or_any_parents(".ENV", false).is_ignore(),
                "expected case-insensitive match for .ENV"
            );
        }

        let sym_dir = tempfile::tempdir().unwrap();
        let outside = sym_dir.path().join("outside_ignore");
        std::fs::write(&outside, "src/\n").unwrap();
        let link_root = sym_dir.path().join("repo");
        std::fs::create_dir_all(&link_root).unwrap();
        let ignore_link = link_root.join(IGNORE_FILE);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &ignore_link).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &ignore_link).is_ok();
        if linked {
            let sym_ig = load_footnote_ignore(&link_root);
            assert!(
                !sym_ig
                    .matched_path_or_any_parents("src/main.rs", false)
                    .is_ignore(),
                "symlinked .footnoteignore must be ignored"
            );
        }
    }

    #[test]
    fn gitignored_outside_git_and_walk_candidates_stay_within_root() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path();
        std::fs::write(parent.join(".gitignore"), "*.rs\n").unwrap();
        let repo = parent.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(repo.join("main.rs"), "fn main() {}\n").unwrap();

        let mut cache = FxHashMap::default();
        assert!(
            !gitignored_outside_git(&repo, "main.rs", &mut cache),
            "above-root .gitignore must not apply inside repo"
        );
        let walked = walk_candidates(&repo);
        assert!(
            walked.iter().any(|p| p == "main.rs"),
            "walk_candidates must not apply above-root .gitignore: {walked:?}"
        );

        let outside = parent.join("outside_ignore");
        std::fs::write(&outside, "*.rs\n").unwrap();
        let sym_repo = parent.join("sym_repo");
        std::fs::create_dir_all(&sym_repo).unwrap();
        std::fs::write(sym_repo.join("lib.rs"), "pub fn f() {}\n").unwrap();
        let sym_gi = sym_repo.join(".gitignore");
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&outside, &sym_gi).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&outside, &sym_gi).is_ok();
        if linked {
            let mut sym_cache = FxHashMap::default();
            assert!(
                !gitignored_outside_git(&sym_repo, "lib.rs", &mut sym_cache),
                "symlinked .gitignore must not be read"
            );
        }
    }
}
