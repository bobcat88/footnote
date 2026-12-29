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

/// File suffixes produced by bundlers or minifiers (never hand-written source).
const BUNDLE_SUFFIXES: &[&str] = &[
    ".bundle.js",
    ".bundle.mjs",
    ".bundle.cjs",
    ".min.js",
    ".min.mjs",
    ".min.cjs",
    ".min.css",
];

/// Extensions eligible for content-based minification detection.
const MINIFIABLE_EXTS: &[&str] = &["js", "mjs", "cjs", "jsx", "ts", "mts", "cts", "tsx", "css"];

/// Minimum byte length before content-based minification heuristics apply.
const MINIFIED_MIN_BYTES: usize = 8192;
/// Average line length (bytes) above which a large JS/TS/CSS file is treated as minified.
const MINIFIED_MAX_AVG_LINE: usize = 300;
/// Single line length (bytes) above which a large JS/TS/CSS file with few lines is treated as minified.
const MINIFIED_MAX_LINE: usize = 4000;
/// Maximum line count for the long-single-line rule (so a long file with one data/regex line is kept).
const MINIFIED_FEW_LINES: usize = 10;

/// Whether a repo-relative path names a bundled or minified asset by suffix (case-insensitive).
pub(crate) fn is_bundle_file_name(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    BUNDLE_SUFFIXES.iter().any(|s| lower.ends_with(s))
}

/// Whether `path` has a JS/TS/CSS extension eligible for content-based minification checks.
fn is_minifiable_ext(path: &str) -> bool {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    name.rsplit_once('.')
        .is_some_and(|(_, ext)| MINIFIABLE_EXTS.iter().any(|e| ext.eq_ignore_ascii_case(e)))
}

/// Whether a JS/TS/CSS file's bytes look minified (never skips non-JS/TS/CSS files).
///
/// Triggers when `content.len() >= 8192` and either average line length exceeds 300 bytes or a
/// single line exceeds 4000 bytes in a file of at most 10 lines.
pub(crate) fn looks_minified(path: &str, content: &[u8]) -> bool {
    if content.len() < MINIFIED_MIN_BYTES || !is_minifiable_ext(path) {
        return false;
    }
    let trimmed = content.strip_suffix(b"\n").unwrap_or(content);
    let mut lines = 0usize;
    let mut max_line = 0usize;
    for line in trimmed.split(|&b| b == b'\n') {
        let len = line.strip_suffix(b"\r").unwrap_or(line).len();
        lines += 1;
        if len > max_line {
            max_line = len;
        }
    }
    let lines = lines.max(1);
    let avg_line = content.len() / lines;
    avg_line > MINIFIED_MAX_AVG_LINE
        || (max_line > MINIFIED_MAX_LINE && lines <= MINIFIED_FEW_LINES)
}

/// Whether `path` (and optionally its bytes) is a bundled or minified asset to skip (#1158).
pub(crate) fn is_minified_or_bundle(path: &str, content: Option<&[u8]>) -> bool {
    is_bundle_file_name(path) || content.is_some_and(|bytes| looks_minified(path, bytes))
}

/// Whether a repo-relative `/` path lives under a dot/skipped folder, matches `.footnoteignore`, or is a bundle/min asset.
pub(crate) fn is_ignored_rel(ig: &ignore::gitignore::Gitignore, rel: &str) -> bool {
    let mut dirs: Vec<&str> = rel.split('/').collect();
    dirs.pop();
    dirs.iter().any(|d| d.starts_with('.') || SKIP.contains(d))
        || is_bundle_file_name(rel)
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

pub(super) enum ReadOutcome {
    Read(Vec<u8>, std::fs::Metadata),
    TooLarge(std::fs::Metadata),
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
    match safe_read_repo_file_outcome(root, canon_root, rel, max_bytes, clean_dirs, bad_dirs)? {
        ReadOutcome::Read(b, m) => Some((b, m)),
        ReadOutcome::TooLarge(_) => None,
    }
}

/// Like `safe_read_repo_file`, but distinguishes a regular file exceeding `max_bytes` from an unreadable or unsafe path.
pub(super) fn safe_read_repo_file_outcome(
    root: &Path,
    canon_root: Option<&Path>,
    rel: &str,
    max_bytes: u64,
    clean_dirs: &mut FxHashSet<String>,
    bad_dirs: &mut FxHashSet<String>,
) -> Option<ReadOutcome> {
    use std::io::Read as _;
    let (norm, meta) = safe_repo_file_meta(root, rel, clean_dirs, bad_dirs)?;
    if meta.len() > max_bytes {
        return Some(ReadOutcome::TooLarge(meta));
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
    if buf.len() as u64 <= max_bytes {
        Some(ReadOutcome::Read(buf, meta))
    } else {
        Some(ReadOutcome::TooLarge(meta))
    }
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
    let norm_rel = rel.replace('\\', "/");
    if Path::new(rel).is_absolute()
        || Path::new(&norm_rel).components().any(|c| {
            matches!(
                c,
                std::path::Component::ParentDir
                    | std::path::Component::Prefix(_)
                    | std::path::Component::RootDir
            )
        })
    {
        return false;
    }
    let mut parts = Vec::new();
    for seg in norm_rel.split('/') {
        match seg {
            "" | "." => continue,
            ".." => return false,
            s => parts.push(s),
        }
    }
    if parts.is_empty() {
        return false;
    }
    let mut file = root.to_path_buf();
    for part in parts {
        file.push(part);
    }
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
        if footnote_core::is_link(dir) {
            if dir != root {
                break;
            }
            continue;
        }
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
                let _ = b.case_insensitive(cfg!(any(windows, target_os = "macos")));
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

    #[test]
    fn skips_bundle_and_minified_file_names() {
        for p in [
            "scenes/motion-studies/spatial.bundle.js",
            "SPATIAL.BUNDLE.JS",
            "dist/mod.bundle.mjs",
            "mod.bundle.cjs",
            "app.min.js",
            "vendor/lib.min.mjs",
            "vendor/lib.min.cjs",
            "styles.min.css",
            "ASSETS/THEME.MIN.CSS",
        ] {
            assert!(is_bundle_file_name(p), "expected bundle/min skip for {p}");
            assert!(
                is_minified_or_bundle(p, None),
                "expected is_minified_or_bundle skip for {p}"
            );
        }
        let ig = ignore::gitignore::Gitignore::empty();
        assert!(is_ignored_rel(
            &ig,
            "scenes/motion-studies/spatial.bundle.js"
        ));
        assert!(is_ignored_rel(&ig, "app.min.js"));
        assert!(is_ignored_rel(&ig, "styles.min.css"));
        assert!(!is_ignored_rel(&ig, "src/app.js"));
        assert!(!is_ignored_rel(&ig, "src/bundle.js"));
        assert!(!is_ignored_rel(&ig, "src/min.js"));
    }

    #[test]
    fn looks_minified_heuristic_thresholds() {
        let single_line_10k = format!("const a={};", "1+".repeat(5120));
        assert!(single_line_10k.len() >= 10_240);
        assert!(is_minified_or_bundle(
            "scenes/spatial.js",
            Some(single_line_10k.as_bytes())
        ));
        assert!(is_minified_or_bundle(
            "src/gen.ts",
            Some(single_line_10k.as_bytes())
        ));
        assert!(is_minified_or_bundle(
            "src/app.css",
            Some(single_line_10k.as_bytes())
        ));

        // 4-line license header + 9 KB minified line: few lines with > 4000-byte line.
        let banner_plus_min = format!("/*\n * lib\n * MIT\n */\nvar x={};\n", "a".repeat(9000));
        assert!(is_minified_or_bundle(
            "src/lib.js",
            Some(banner_plus_min.as_bytes())
        ));

        // Non-JS/TS/CSS files are never skipped by the content heuristic.
        assert!(!is_minified_or_bundle(
            "src/generated.rs",
            Some(single_line_10k.as_bytes())
        ));
        assert!(!is_minified_or_bundle(
            "src/data.py",
            Some(single_line_10k.as_bytes())
        ));
        assert!(!is_minified_or_bundle(
            "src/table.go",
            Some(single_line_10k.as_bytes())
        ));

        // Small 500-byte single-line helper must NOT be skipped.
        let small_helper = format!("export const f = () => '{}';\n", "x".repeat(470));
        assert!(small_helper.len() < MINIFIED_MIN_BYTES);
        assert!(!is_minified_or_bundle(
            "src/helper.js",
            Some(small_helper.as_bytes())
        ));

        // Normal multi-line .js/.ts/.rs files must NOT be skipped even when > 8 KB.
        let normal_js = "export function add(a, b) { return a + b; }\n".repeat(250);
        assert!(normal_js.len() >= MINIFIED_MIN_BYTES);
        assert!(!is_minified_or_bundle(
            "src/math.js",
            Some(normal_js.as_bytes())
        ));
        assert!(!is_minified_or_bundle(
            "src/math.ts",
            Some(normal_js.as_bytes())
        ));

        // Hand-written JS file with many normal lines and one long data/regex line must NOT be skipped.
        let with_one_long_line = format!(
            "{}const RE = '{}';\n",
            "const line = 1;\n".repeat(300),
            "a".repeat(5000)
        );
        assert!(with_one_long_line.len() >= MINIFIED_MIN_BYTES);
        assert!(!is_minified_or_bundle(
            "src/patterns.js",
            Some(with_one_long_line.as_bytes())
        ));
    }

    #[test]
    fn candidates_skips_bundle_and_min_assets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("scenes/motion-studies")).unwrap();
        std::fs::write(
            root.join("scenes/motion-studies/spatial.bundle.js"),
            "var a=1;\n",
        )
        .unwrap();
        std::fs::write(root.join("app.min.js"), "var b=2;\n").unwrap();
        std::fs::write(root.join("styles.min.css"), "body{}\n").unwrap();
        std::fs::write(root.join("main.js"), "export function ok() { return 1; }\n").unwrap();
        let files = candidates(root);
        assert_eq!(files, vec!["main.js"]);
    }

    #[test]
    fn gitignored_outside_git_validates_rel_and_respects_case_flag() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join(".gitignore"), "IGNORED.RS\n").unwrap();
        let mut cache = FxHashMap::default();

        assert!(!gitignored_outside_git(root, "../IGNORED.RS", &mut cache));
        assert!(!gitignored_outside_git(
            root,
            "sub/../IGNORED.RS",
            &mut cache
        ));
        assert!(!gitignored_outside_git(root, "", &mut cache));
        assert!(gitignored_outside_git(root, "IGNORED.RS", &mut cache));
        assert_eq!(
            gitignored_outside_git(root, "ignored.rs", &mut cache),
            cfg!(any(windows, target_os = "macos"))
        );
    }
}
