use crate::git_query::{GIT_TIMEOUT, has_untrusted_filter, run_git_command};
use std::{
    fs,
    io::Read,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

pub(super) const MAX_COMMIT_FILES: usize = 12;

/// Whether a commit subject is a Conventional Commit of type `fix`: `fix:`, `fix(scope):` or `fix!:`.
pub(super) fn is_fix_subject(subject: &str) -> bool {
    let Some(head) = subject.get(..3).filter(|h| h.eq_ignore_ascii_case("fix")) else {
        return false;
    };
    let mut rest = &subject[head.len()..];
    if let Some(scoped) = rest.strip_prefix('(') {
        let Some((scope, tail)) = scoped.split_once(')') else {
            return false;
        };
        if scope.is_empty() || scope.contains(['(', ':']) {
            return false;
        }
        rest = tail;
    }
    rest.strip_prefix('!').unwrap_or(rest).starts_with(':')
}

/// The time budget of a hook's quick git query. Unit tests (`cfg!(test)`) enforce a 5 s floor so
/// parallel test load does not starve git subprocesses; debug builds also let
/// `FOOTNOTE_HOOK_GIT_TIMEOUT_MS` raise the budget, while release builds always use `default_ms`.
pub(super) fn quick_git_timeout(default_ms: u64) -> Duration {
    let default_ms = if cfg!(test) {
        default_ms.max(5_000)
    } else {
        default_ms
    };
    let raised = if cfg!(debug_assertions) {
        std::env::var("FOOTNOTE_HOOK_GIT_TIMEOUT_MS").ok()
    } else {
        None
    };
    git_timeout_from(raised.as_deref(), default_ms)
}

/// `raised` (milliseconds) when it parses and is at least `default_ms`; otherwise the default.
pub(super) fn git_timeout_from(raised: Option<&str>, default_ms: u64) -> Duration {
    let ms = raised
        .and_then(|v| v.trim().parse::<u64>().ok())
        .map_or(default_ms, |v| v.max(default_ms));
    Duration::from_millis(ms)
}

/// The newest `fix:` commit of this checkout since `since` (unix seconds) that `asked` does not hold yet, with the commits'
/// SHAs and the repo-relative files the newest one changed. `None` when git is slow, fails, or there is no such commit.
pub(super) fn fix_commits_since(
    cwd: &str,
    since: u64,
    asked: &[String],
) -> Option<(Vec<String>, Vec<String>)> {
    let timeout = quick_git_timeout(1500);
    let (code, log) = git_run(
        cwd,
        &["log", "-n", "10", "--format=%H%x09%ct%x09%s"],
        timeout,
    )?;
    if code != Some(0) {
        return None;
    }
    let shas: Vec<String> = log
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, '\t');
            let (sha, at, subject) = (parts.next()?, parts.next()?, parts.next()?);
            (sha.len() >= 7
                && sha.bytes().all(|b| b.is_ascii_hexdigit())
                && at.parse::<u64>().ok()? >= since
                && is_fix_subject(subject)
                && !asked.iter().any(|known| known == sha))
            .then(|| sha.to_owned())
        })
        .collect();
    let newest = shas.first()?;
    let (code, names) = git_run(
        cwd,
        &[
            "diff-tree",
            "-z",
            "--no-commit-id",
            "--name-only",
            "-r",
            "--root",
            newest,
        ],
        timeout,
    )?;
    let files = if code == Some(0) {
        names
            .split('\0')
            .filter(|f| {
                !f.is_empty()
                    && f.len() <= 240
                    && !f.chars().any(char::is_control)
                    && !f.split('/').any(|part| part.starts_with('.'))
            })
            .take(MAX_COMMIT_FILES)
            .map(str::to_owned)
            .collect()
    } else {
        vec![]
    };
    Some((shas, files))
}

/// The files changed in the working tree (from `git status --porcelain`), offered as `code` anchors for the memories being
/// saved, so a code lookup later finds them (CODE-GRAPH-DESIGN.md section 12). Paths only; nothing is read from the files.
///
/// `touched` are the files the session itself edited (#693): they stay on offer after the work was committed, when the
/// working tree is clean again. They come first, then the working tree's files, without duplicates.
pub(super) fn changed_hint(status: &str, touched: &[String]) -> String {
    let mut files: Vec<&str> = touched.iter().rev().map(String::as_str).collect();
    let tree = status
        .lines()
        // `git` trims its output, so the first line may have lost its leading space: split on the status word, not a column.
        .filter_map(|l| l.trim_start().split_once(' ').map(|(_, p)| p.trim_start()))
        .map(|p| p.rsplit(" -> ").next().unwrap_or(p).trim_matches('"'))
        .filter(|p| !p.is_empty() && !p.ends_with('/'));
    for file in tree {
        if !files.contains(&file) {
            files.push(file);
        }
    }
    files.truncate(20);
    if files.is_empty() {
        return String::new();
    }
    format!(
        "\nFiles this session changed or that are changed in this working tree: {}. In each memory about some of them, list those files (and any symbol it is about) in \"code\".",
        files.join(", ")
    )
}

fn dest_diff_path(raw: &str) -> String {
    let normalized = raw.trim().replace('\\', "/");
    if let (Some(open), Some(close)) = (normalized.find('{'), normalized.rfind('}'))
        && open < close
        && let Some((_, rhs)) = normalized[open + 1..close].split_once(" => ")
    {
        let mut out = String::with_capacity(normalized.len());
        out.push_str(&normalized[..open]);
        out.push_str(rhs);
        out.push_str(&normalized[close + 1..]);
        return out.to_ascii_lowercase();
    }
    if let Some((_, rhs)) = normalized.split_once(" => ") {
        return rhs.trim().to_ascii_lowercase();
    }
    normalized.to_ascii_lowercase()
}

/// Whether a `git diff --numstat` path is a lockfile or generated artifact excluded from diff-slice sizing (#330).
pub(super) fn is_excluded_diff_path(path: &str) -> bool {
    let norm = dest_diff_path(path);
    if norm.is_empty() {
        return false;
    }
    if norm.starts_with("generated/")
        || norm.contains("/generated/")
        || norm.starts_with("dist/")
        || norm.contains("/dist/")
    {
        return true;
    }
    let file_name = norm.rsplit('/').next().unwrap_or(&norm);
    if file_name.ends_with(".lock")
        || file_name.ends_with(".lockb")
        || matches!(
            file_name,
            "package-lock.json"
                | "npm-shrinkwrap.json"
                | "pnpm-lock.yaml"
                | "go.sum"
                | "package.resolved"
                | "packages.lock.json"
                | "gradle.lockfile"
        )
    {
        return true;
    }
    file_name.ends_with(".min.js")
        || file_name.ends_with(".min.css")
        || file_name.ends_with(".js.map")
        || file_name.ends_with(".css.map")
        || file_name.ends_with(".pb.go")
        || file_name.ends_with(".pb.rs")
        || file_name.ends_with("_pb2.py")
        || file_name.ends_with(".g.dart")
        || file_name.contains(".generated.")
        || file_name.ends_with(".gen.go")
        || file_name.ends_with(".snap")
}

/// Sum added + deleted lines from `git diff --numstat`, skipping binary entries and excluded paths (#330).
pub(super) fn count_numstat_lines(numstat: &str) -> u64 {
    let mut total = 0u64;
    for line in numstat.lines() {
        let mut parts = line.splitn(3, '\t');
        let (Some(added), Some(deleted), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        if added == "-" || deleted == "-" || is_excluded_diff_path(path) {
            continue;
        }
        let (Ok(a), Ok(d)) = (added.parse::<u64>(), deleted.parse::<u64>()) else {
            continue;
        };
        total = total.saturating_add(a.saturating_add(d));
    }
    total
}

/// Total uncommitted added + deleted lines in `cwd`, excluding lockfiles and generated files (#330).
pub(super) fn uncommitted_diff_lines(cwd: &str, head: Option<&str>) -> Option<u64> {
    let timeout = quick_git_timeout(500);
    diff_lines_with(head, |args| git_run(cwd, args, timeout))
}

fn diff_lines_with(
    head: Option<&str>,
    mut run: impl FnMut(&[&str]) -> Option<(Option<i32>, String)>,
) -> Option<u64> {
    let mut args = vec![
        "diff",
        "--numstat",
        "--no-ext-diff",
        "--no-textconv",
        "--ignore-submodules=all",
    ];
    let mut count = |args: &[&str]| {
        let (code, out) = run(args)?;
        (code == Some(0)).then(|| count_numstat_lines(&out))
    };
    if let Some(head) = head {
        args.extend([head, "--"]);
        return count(&args);
    }

    // An unborn branch has no HEAD to diff against. Count the index and worktree separately.
    let unstaged = count(&args);
    args.push("--cached");
    let cached = count(&args);
    match (cached, unstaged) {
        (Some(a), Some(b)) => Some(a.saturating_add(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

#[cfg(test)]
#[test]
fn diff_line_queries_disable_external_drivers_and_skip_unborn_head() {
    let head = "1111111111111111111111111111111111111111";
    for (head, expected_calls, expected_lines) in [(Some(head), 1, 2), (None, 2, 5)] {
        let mut calls = 0;
        let lines = diff_lines_with(head, |args| {
            calls += 1;
            assert!(args.contains(&"--no-ext-diff"));
            assert!(args.contains(&"--no-textconv"));
            assert!(args.contains(&"--ignore-submodules=all"));
            assert_eq!(
                args.get(5).copied(),
                head.or_else(|| (calls == 2).then_some("--cached"))
            );
            let numstat = if calls == 1 {
                "2\t0\ta.txt"
            } else {
                "1\t2\ta.txt"
            };
            Some((Some(0), numstat.to_owned()))
        });
        assert_eq!(calls, expected_calls);
        assert_eq!(lines, Some(expected_lines));
    }
}

/// Parsed `HEAD` state of a checkout or linked worktree, read directly from `<git_dir>/HEAD` (#88).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum HeadState {
    Branch(String),
    Ref(String),
    Detached(String),
}

impl HeadState {
    pub(super) fn label(&self) -> String {
        match self {
            Self::Branch(b) => format!("branch:{b}"),
            Self::Ref(r) => format!("ref:{r}"),
            Self::Detached(sha) => format!("detached:{sha}"),
        }
    }

    pub(super) fn prompt_branch(&self) -> Option<&str> {
        match self {
            Self::Branch(b) if super::is_prompt_name(b, b"/") => Some(b),
            _ => None,
        }
    }
}

/// What `project_of`, `primary_root`, and branch context cues (#88) need from a repository.
pub(super) struct RepoFacts {
    /// The primary checkout: the repository's folder, or for a linked worktree the folder holding the shared `.git`.
    pub(super) main_root: PathBuf,
    /// The current checkout root (same as `main_root` for the main checkout, or the linked worktree's folder).
    pub(super) worktree_root: PathBuf,
    /// This checkout's own git directory (`.git` for main checkout, `.git/worktrees/<name>` for linked worktree).
    pub(super) git_dir: PathBuf,
    /// Current `HEAD` state read directly from `<git_dir>/HEAD`.
    pub(super) head: HeadState,
    /// Resolved commit SHA of `HEAD` (loose ref or `packed-refs`), when present.
    pub(super) head_oid: Option<String>,
    /// Detected base branch ref (e.g. `refs/remotes/origin/main`, `refs/heads/main`, `refs/heads/master`), when present.
    pub(super) base_ref: Option<String>,
    /// Resolved commit SHA of `base_ref`, when present.
    pub(super) base_oid: Option<String>,
    /// The first `remote.origin.url`, when the repository has one.
    pub(super) origin: Option<String>,
    /// Whether `<common_dir>/config` defines any `[filter ...]` section (fail-closed guard for working-tree status).
    pub(super) has_repo_filter: bool,
}

impl RepoFacts {
    /// Deterministic, privacy-safe fingerprint of `(git_dir, HEAD branch/detached, base ref)` (#88).
    /// Changes on branch switch or worktree switch; stays stable across normal commits on the same branch.
    pub(super) fn branch_context_hash(&self) -> String {
        let key = format!(
            "{}\0{}\0{}",
            self.git_dir.to_string_lossy(),
            self.head.label(),
            self.base_ref.as_deref().unwrap_or("")
        );
        footnote_core::hash(key.as_bytes())[..16].to_string()
    }
}

pub(super) enum Repo {
    Read(Box<RepoFacts>),
    /// No repository at or above the folder.
    Absent,
    /// Anything out of the ordinary: git answers, as it did for every folder before.
    AskGit,
}

pub(super) fn is_valid_oid(s: &str) -> bool {
    (40..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(super) fn is_safe_ref_name(r: &str) -> bool {
    r.starts_with("refs/")
        && !r.contains("..")
        && !r.contains('\\')
        && !r.ends_with('/')
        && !r
            .chars()
            .any(|c| c.is_control() || matches!(c, ' ' | '~' | '^' | ':' | '?' | '*' | '['))
}

pub(super) fn parse_head(git_dir: &Path) -> Option<HeadState> {
    let head = git_dir.join("HEAD");
    if footnote_core::is_link(&head) || !fs::symlink_metadata(&head).is_ok_and(|m| m.is_file()) {
        return None;
    }
    let text = small_text(&head, 256)?;
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("ref:") {
        let target = rest.trim();
        if !is_safe_ref_name(target) {
            return None;
        }
        if let Some(branch) = target.strip_prefix("refs/heads/")
            && !branch.is_empty()
        {
            return Some(HeadState::Branch(branch.to_string()));
        }
        return Some(HeadState::Ref(target.to_string()));
    }
    is_valid_oid(trimmed).then(|| HeadState::Detached(trimmed.to_ascii_lowercase()))
}

pub(super) fn packed_ref_oid(common_dir: &Path, ref_name: &str) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = open_no_follow(&common_dir.join("packed-refs"))?;
    let mut reader = BufReader::new(file.take(4 * 1024 * 1024));
    let mut line = String::new();
    while reader.read_line(&mut line).ok()? > 0 {
        let trimmed = line.trim();
        if !trimmed.is_empty()
            && !trimmed.starts_with(['#', '^'])
            && let Some((oid, name)) = trimmed.split_once(' ')
            && name.trim() == ref_name
            && is_valid_oid(oid)
        {
            return Some(oid.to_ascii_lowercase());
        }
        line.clear();
    }
    None
}

pub(super) fn resolve_ref_oid(common_dir: &Path, git_dir: &Path, ref_name: &str) -> Option<String> {
    let mut current = ref_name.to_string();
    for _ in 0..4 {
        if !is_safe_ref_name(&current) {
            return None;
        }
        let rel = normalize_git_rel(&current);
        let loose = if git_dir != common_dir {
            small_text(&git_dir.join(&rel), 256).or_else(|| small_text(&common_dir.join(&rel), 256))
        } else {
            small_text(&common_dir.join(&rel), 256)
        };
        if let Some(text) = loose {
            let trimmed = text.trim();
            if let Some(target) = trimmed.strip_prefix("ref:") {
                current = target.trim().to_string();
                continue;
            }
            return is_valid_oid(trimmed).then(|| trimmed.to_ascii_lowercase());
        }
        return packed_ref_oid(common_dir, &current);
    }
    None
}

pub(super) fn detect_base_ref(common_dir: &Path, git_dir: &Path) -> Option<(String, String)> {
    let mut candidates: Vec<String> = Vec::with_capacity(6);
    if let Some(origin_head) = small_text(
        &common_dir.join(normalize_git_rel("refs/remotes/origin/HEAD")),
        256,
    ) && let Some(target) = origin_head.trim().strip_prefix("ref:").map(str::trim)
        && is_safe_ref_name(target)
    {
        candidates.push(target.to_string());
        if let Some(name) = target.strip_prefix("refs/remotes/origin/")
            && !name.is_empty()
        {
            candidates.push(format!("refs/heads/{name}"));
        }
    }
    for fallback in [
        "refs/remotes/origin/main",
        "refs/heads/main",
        "refs/remotes/origin/master",
        "refs/heads/master",
    ] {
        if !candidates.iter().any(|c| c == fallback) {
            candidates.push(fallback.to_string());
        }
    }
    for cand in candidates {
        if let Some(oid) = resolve_ref_oid(common_dir, git_dir, &cand) {
            return Some((cand, oid));
        }
    }
    None
}

pub(super) fn strip_verbatim(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    if let Some(s) = p.to_str()
        && let Some(rest) = footnote_core::path_map::strip_windows_verbatim_drive_str(s)
    {
        return PathBuf::from(rest);
    }
    p
}

pub(super) fn open_no_follow(path: &Path) -> Option<fs::File> {
    #[cfg(windows)]
    {
        use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
        const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)
            .ok()?;
        let meta = f.metadata().ok()?;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 || !meta.is_file() {
            return None;
        }
        Some(f)
    }
    #[cfg(not(windows))]
    {
        if !fs::symlink_metadata(path).ok()?.file_type().is_file() {
            return None;
        }
        fs::File::open(path).ok()
    }
}

pub(super) fn normalize_git_rel(raw: &str) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(raw.replace('/', "\\"))
    }
    #[cfg(not(windows))]
    {
        PathBuf::from(raw)
    }
}

/// The repository around `cwd`, read from its files instead of starting `git` on every hook event. A `git` start costs
/// a few milliseconds on a local disk and tens of milliseconds on a folder shared into a container, WSL, or Windows.
///
/// Only the two plain layouts are read here: a folder with a `.git` directory, and a linked worktree of one. The search
/// walks up like git's and stops where it does, at the end of `cwd`'s filesystem. Everything else is left to git
/// (`Repo::AskGit`): a git environment variable that moves the repository or adds config, a bare repository, a submodule
/// or separate git directory, a `.git` that git itself would not accept, and a config that includes other files, rewrites
/// URLs or moves the work tree. The config is only read as text: nothing it names is run. Two known differences from git
/// remain. A repository git refuses for its owner (`safe.directory`) gets its origin's name here, its folder's name from
/// git. A `url.<base>.insteadOf` in the user's own config is not applied, which changes the name only when it rewrites
/// the repository part of the URL.
pub(super) fn read_repo(cwd: &str) -> Repo {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    const MOVES_THE_ANSWER: [&str; 7] = [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_CEILING_DIRECTORIES",
        "GIT_DISCOVERY_ACROSS_FILESYSTEM",
        "GIT_CONFIG_COUNT",
        "GIT_CONFIG_PARAMETERS",
    ];
    if MOVES_THE_ANSWER
        .iter()
        .any(|key| std::env::var_os(key).is_some())
    {
        return Repo::AskGit;
    }
    let Ok(start) = fs::canonicalize(cwd) else {
        return Repo::AskGit;
    };
    #[cfg(unix)]
    let Ok(device) = fs::metadata(&start).map(|m| m.dev()) else {
        return Repo::AskGit;
    };
    // What git requires of a git directory, apart from its HEAD.
    let holds_objects = |dir: &Path| {
        let objects = dir.join("objects");
        let refs = dir.join("refs");
        footnote_core::no_links(&objects).is_ok()
            && footnote_core::no_links(&refs).is_ok()
            && objects.is_dir()
            && refs.is_dir()
    };
    for dir in start.ancestors() {
        // Git stops looking where the filesystem `cwd` is on ends (a mount point, `/mnt/c` in WSL).
        #[cfg(unix)]
        match fs::metadata(dir).map(|m| m.dev()) {
            Ok(d) if d == device => {}
            Ok(_) => return Repo::Absent,
            Err(_) => return Repo::AskGit,
        }
        let dot_git = dir.join(".git");
        let entry = match fs::symlink_metadata(&dot_git) {
            Ok(entry) => entry,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                // A bare repository has no `.git` entry: it is the folder itself.
                if dir.join("HEAD").exists() && holds_objects(dir) {
                    return Repo::AskGit;
                }
                continue;
            }
            Err(_) => return Repo::AskGit,
        };
        if footnote_core::no_links(&dot_git).is_err() {
            return Repo::AskGit;
        }
        let (worktree_root, git_dir, common_dir, main_root, head) = if entry.is_dir() {
            let Some(head) = parse_head(&dot_git) else {
                return Repo::AskGit;
            };
            if !holds_objects(&dot_git) || dot_git.join("commondir").exists() {
                return Repo::AskGit;
            }
            let root = strip_verbatim(dir.to_path_buf());
            let git_dir = strip_verbatim(dot_git);
            (root.clone(), git_dir.clone(), git_dir, root, head)
        } else if entry.is_file() {
            // A linked worktree: `.git` names its own git directory, whose `commondir` names the shared one. Without a
            // `commondir` it is a submodule or a separate git directory, whose work tree only its config knows.
            let Some(git_dir) = small_text(&dot_git, 4096).and_then(|text| {
                let target = text.trim().strip_prefix("gitdir:")?.trim();
                if target.is_empty() {
                    return None;
                }
                let joined = dir.join(normalize_git_rel(target));
                footnote_core::no_links(&joined).ok()?;
                fs::canonicalize(&joined).ok()
            }) else {
                return Repo::AskGit;
            };
            let commondir_path = git_dir.join("commondir");
            if footnote_core::no_links(&commondir_path).is_err() {
                return Repo::AskGit;
            }
            let Some(common) = small_text(&commondir_path, 4096).and_then(|text| {
                let rel = text.trim();
                if rel.is_empty() {
                    return None;
                }
                let joined = git_dir.join(normalize_git_rel(rel));
                footnote_core::no_links(&joined).ok()?;
                let common = fs::canonicalize(&joined).ok()?;
                footnote_core::no_links(&common).ok()?;
                Some(common)
            }) else {
                return Repo::AskGit;
            };
            // Verify `git_dir` sits strictly inside `<main_root>/.git/worktrees/`.
            let worktrees_dir = common.join("worktrees");
            if footnote_core::no_links(&worktrees_dir).is_err() {
                return Repo::AskGit;
            }
            let Ok(canon_worktrees) = fs::canonicalize(&worktrees_dir) else {
                return Repo::AskGit;
            };
            if !git_dir.starts_with(&canon_worktrees) || git_dir == canon_worktrees {
                return Repo::AskGit;
            }
            // Verify `<git_dir>/gitdir` points back to `<dir>/.git`.
            let back_gitdir_path = git_dir.join("gitdir");
            if footnote_core::no_links(&back_gitdir_path).is_err() {
                return Repo::AskGit;
            }
            let Some(back_matches) = small_text(&back_gitdir_path, 4096).and_then(|text| {
                let back_rel = text.trim();
                if back_rel.is_empty() {
                    return None;
                }
                let raw_back = git_dir.join(normalize_git_rel(back_rel));
                footnote_core::no_links(&raw_back).ok()?;
                let canon_back = fs::canonicalize(&raw_back).ok()?;
                let canon_dot_git = fs::canonicalize(&dot_git).ok()?;
                Some(canon_back == canon_dot_git)
            }) else {
                return Repo::AskGit;
            };
            if !back_matches {
                return Repo::AskGit;
            }
            let Some(head) = parse_head(&git_dir) else {
                return Repo::AskGit;
            };
            let main_root = common.parent().map(|p| strip_verbatim(p.to_path_buf()));
            match main_root {
                Some(main_root)
                    if common.file_name().is_some_and(|name| name == ".git")
                        && holds_objects(&common) =>
                {
                    (
                        strip_verbatim(dir.to_path_buf()),
                        strip_verbatim(git_dir),
                        strip_verbatim(common),
                        main_root,
                        head,
                    )
                }
                _ => return Repo::AskGit,
            }
        } else {
            return Repo::AskGit;
        };
        let Some((origin, has_repo_filter)) = small_text(&common_dir.join("config"), 64 * 1024)
            .as_deref()
            .and_then(config_in_repo)
        else {
            return Repo::AskGit;
        };
        let head_oid = match &head {
            HeadState::Detached(sha) => Some(sha.clone()),
            HeadState::Branch(b) => {
                resolve_ref_oid(&common_dir, &git_dir, &format!("refs/heads/{b}"))
            }
            HeadState::Ref(r) => resolve_ref_oid(&common_dir, &git_dir, r),
        };
        let (base_ref, base_oid) = match detect_base_ref(&common_dir, &git_dir) {
            Some((r, oid)) => (Some(r), Some(oid)),
            None => (None, None),
        };
        return Repo::Read(Box::new(RepoFacts {
            main_root,
            worktree_root,
            git_dir,
            head,
            head_oid,
            base_ref,
            base_oid,
            origin,
            has_repo_filter,
        }));
    }
    Repo::Absent
}

/// A small text file, or `None` when it is missing, a symlink/reparse point, larger than `limit` bytes or not UTF-8.
pub(super) fn small_text(path: &Path, limit: u64) -> Option<String> {
    let mut text = String::new();
    open_no_follow(path)?
        .take(limit + 1)
        .read_to_string(&mut text)
        .ok()?;
    (text.len() as u64 <= limit).then_some(text)
}

/// The first `remote.origin.url` of a repository's `config`: `Some(None)` when it has none, and `None` when only git can
/// tell. That is a config that includes other files, rewrites URLs (`url.<base>.insteadOf`), moves the work tree, or is
/// written in a form this reader does not follow (quotes, escapes, continued lines, a key beside its section header).
#[cfg(test)]
pub(super) fn origin_in_config(config: &str) -> Option<Option<String>> {
    config_in_repo(config).map(|(origin, _)| origin)
}

pub(super) fn config_in_repo(config: &str) -> Option<(Option<String>, bool)> {
    #[derive(PartialEq)]
    enum Section {
        Origin,
        Core,
        Extensions,
        Other,
    }
    let mut section = Section::Other;
    let mut origin = None;
    let mut has_repo_filter = false;
    for line in config.lines().map(str::trim) {
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.ends_with('\\') {
            return None;
        }
        if let Some(rest) = line.strip_prefix('[') {
            let (header, after) = rest.split_once(']')?;
            let after = after.trim();
            if !after.is_empty() && !after.starts_with(['#', ';']) {
                return None;
            }
            let header = header.trim();
            let (name, subsection) = if let Some((n, s)) = header.split_once(char::is_whitespace) {
                (n, s)
            } else if header.contains('"') {
                // Valid git config allows `[filter"evil"]` with no whitespace before the subsection quote.
                return None;
            } else {
                (header, "")
            };
            let lower = name.to_ascii_lowercase();
            if lower == "filter" {
                has_repo_filter = true;
            }
            section = match lower.as_str() {
                "include" | "includeif" | "url" => return None,
                // The older `[section.subsection]` spelling.
                name if name.contains('.') => return None,
                "remote" if subsection.trim() == "\"origin\"" => Section::Origin,
                "core" => Section::Core,
                "extensions" => Section::Extensions,
                _ => Section::Other,
            };
            continue;
        }
        let (key, value) = match line.split_once('=') {
            Some((key, value)) => (key.trim().to_ascii_lowercase(), Some(value.trim())),
            None => (line.to_ascii_lowercase(), None),
        };
        let moves_the_work_tree = match section {
            Section::Core => key == "worktree" || (key == "bare" && value != Some("false")),
            Section::Extensions => key == "worktreeconfig",
            _ => false,
        };
        if moves_the_work_tree {
            return None;
        }
        if section == Section::Origin && key == "url" {
            let value = value?;
            if value.contains(['"', '\\']) {
                return None;
            }
            let url = value.split(['#', ';']).next().unwrap_or_default().trim();
            if url.is_empty() {
                return None;
            }
            // `git remote get-url` prints the first of several.
            origin.get_or_insert_with(|| url.to_owned());
        }
    }
    Some((origin, has_repo_filter))
}

/// The repository name a remote URL ends with, lowercased: `git@host:org/Repo.git` is `repo`.
pub(super) fn name_in_remote(remote: &str) -> String {
    let name = remote
        .trim_end_matches('/')
        .rsplit(['/', ':'])
        .next()
        .unwrap_or_default()
        .trim_end_matches(".git");
    crate::memory::project_scope(name)
}

pub(super) fn folder_name(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    crate::memory::project_scope(&name)
}

pub(super) fn normalized_scratch_path(path: &Path) -> PathBuf {
    let p = fs::canonicalize(path)
        .or_else(|_| std::path::absolute(path))
        .unwrap_or_else(|_| path.to_path_buf());
    strip_verbatim(p)
}

pub(super) fn is_dated_scratch_name(name: &str) -> bool {
    let b = name.as_bytes();
    let ymd_dash = b.len() >= 10
        && b[0..4].iter().all(|c| c.is_ascii_digit())
        && b[4] == b'-'
        && b[5..7].iter().all(|c| c.is_ascii_digit())
        && b[7] == b'-'
        && b[8..10].iter().all(|c| c.is_ascii_digit())
        && (b.len() == 10 || matches!(b[10], b'-' | b'_' | b' ' | b'.'));
    let ymd_compact = b.len() >= 9
        && (b.starts_with(b"19") || b.starts_with(b"20"))
        && b[0..8].iter().all(|c| c.is_ascii_digit())
        && matches!(b[8], b'-' | b'_' | b' ' | b'.');
    ymd_dash || ymd_compact
}

pub(super) fn same_path_ci(a: &Path, b: &Path) -> bool {
    if cfg!(windows) {
        a.to_string_lossy()
            .trim_end_matches(['\\', '/'])
            .eq_ignore_ascii_case(b.to_string_lossy().trim_end_matches(['\\', '/']))
    } else {
        a == b
    }
}

/// True when a non-git `cwd` is an ephemeral scratch/temp folder that must not mint a permanent scope (#221).
pub(super) fn is_ephemeral_scratch_path(path: &Path) -> bool {
    let raw_abs = strip_verbatim(std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf()));
    let norm = normalized_scratch_path(path);
    let sys_temp_raw = strip_verbatim(std::env::temp_dir());
    let sys_temp_canon = normalized_scratch_path(&sys_temp_raw);
    let mut temp_roots: Vec<PathBuf> = vec![sys_temp_raw, sys_temp_canon];
    for extra in ["/tmp", "/var/tmp", r"C:\Windows\Temp"] {
        let p = PathBuf::from(extra);
        temp_roots.push(p);
    }

    for candidate in [&raw_abs, &norm] {
        for root in &temp_roots {
            // `ancestors()` starts at the path itself, so the root and any depth below it match.
            if candidate.ancestors().any(|a| same_path_ci(a, root)) {
                return true;
            }
        }
        let comps: Vec<String> = candidate
            .components()
            .filter_map(|c| match c {
                std::path::Component::Normal(s) => Some(s.to_string_lossy().to_ascii_lowercase()),
                _ => None,
            })
            .collect();
        if comps.windows(2).any(|w| w[0] == ".t3" && w[1] == "scratch") {
            return true;
        }
        if comps
            .iter()
            .any(|c| c == "scratch" || c == "scratchpad" || is_dated_scratch_name(c))
        {
            return true;
        }
        if let Some(leaf) = comps.last()
            && (matches!(leaf.as_str(), "tmp" | "temp")
                || leaf.starts_with(".tmp")
                || leaf.starts_with("tmp-")
                || leaf.starts_with("tmp_")
                || leaf.starts_with("tmp.")
                || leaf.starts_with("temp-")
                || leaf.starts_with("temp_")
                || leaf.starts_with("scratch-")
                || leaf.starts_with("scratch_"))
        {
            return true;
        }
    }
    false
}

pub(super) fn project_of_repo(cwd: &str, repo: &Repo) -> String {
    match repo {
        Repo::Read(facts) => {
            let name = facts.origin.as_deref().map(name_in_remote);
            name.filter(|name| !name.is_empty())
                .unwrap_or_else(|| folder_name(&facts.main_root))
        }
        Repo::Absent => {
            let path = Path::new(cwd);
            if is_ephemeral_scratch_path(path) {
                "global".into()
            } else {
                let name = folder_name(path);
                if name.is_empty() {
                    "global".into()
                } else {
                    name
                }
            }
        }
        Repo::AskGit => project_from_git(cwd),
    }
}

/// Resolve the agent's scope from the origin name, primary checkout, or working directory.
pub(crate) fn project_of(cwd: &str) -> String {
    project_of_repo(cwd, &read_repo(cwd))
}

/// Bind a startup to the caller's conversation, never the resident daemon's environment.
/// Outside Git the canonical folder still separates two same-named projects.
pub(crate) fn handoff_key(
    cwd: &str,
    worktree: Option<String>,
    thread: Option<&str>,
) -> Option<String> {
    let workspace = worktree.or_else(|| {
        let path = strip_verbatim(fs::canonicalize(cwd).ok()?);
        Some(footnote_core::hash(path.to_string_lossy().as_bytes()))
    })?;
    match thread {
        Some(id) => Some(footnote_core::hash(format!("{workspace}\0{id}").as_bytes())),
        None => Some(workspace),
    }
}

/// Deterministic branch/worktree key for scoping session handoffs (#666).
pub(super) fn handoff_context_of_repo(cwd: &str, repo: &Repo) -> Option<String> {
    match repo {
        Repo::Read(facts) => Some(facts.branch_context_hash()),
        Repo::AskGit => {
            let raw_git_dir = git(cwd, &["rev-parse", "--absolute-git-dir"]);
            if raw_git_dir.is_empty() {
                return None;
            }
            let git_dir_path = fs::canonicalize(&raw_git_dir)
                .map(strip_verbatim)
                .unwrap_or_else(|_| PathBuf::from(&raw_git_dir));
            let raw_common = git(cwd, &["rev-parse", "--git-common-dir"]);
            let common_dir_path = if raw_common.is_empty() {
                git_dir_path.clone()
            } else {
                let p = Path::new(&raw_common);
                let joined = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    Path::new(cwd).join(p)
                };
                fs::canonicalize(&joined)
                    .map(strip_verbatim)
                    .unwrap_or(joined)
            };
            let head_label = {
                let sym = git(cwd, &["symbolic-ref", "-q", "HEAD"]);
                if !sym.is_empty() {
                    if let Some(b) = sym.strip_prefix("refs/heads/") {
                        format!("branch:{b}")
                    } else {
                        format!("ref:{sym}")
                    }
                } else {
                    let sha = git(cwd, &["rev-parse", "HEAD"]);
                    if !sha.is_empty() {
                        format!("detached:{}", sha.to_ascii_lowercase())
                    } else {
                        let abbrev = git(cwd, &["rev-parse", "--abbrev-ref", "HEAD"]);
                        if abbrev.is_empty() {
                            return None;
                        }
                        abbrev
                    }
                }
            };
            let base_ref = detect_base_ref(&common_dir_path, &git_dir_path).map(|(r, _)| r);
            let key = format!(
                "{}\0{}\0{}",
                git_dir_path.to_string_lossy(),
                head_label,
                base_ref.as_deref().unwrap_or("")
            );
            Some(footnote_core::hash(key.as_bytes())[..16].to_string())
        }
        Repo::Absent => None,
    }
}

/// Deterministic branch/worktree key for `cwd`, used by both hooks and MCP `footnote_remember` (#666).
pub(crate) fn handoff_context_of(cwd: &str) -> Option<String> {
    handoff_context_of_repo(cwd, &read_repo(cwd))
}

pub(super) fn project_from_git(cwd: &str) -> String {
    let name = name_in_remote(&git(cwd, &["remote", "get-url", "origin"]));
    if !name.is_empty() {
        return name;
    }
    let top = git(cwd, &["rev-parse", "--show-toplevel"]);
    if top.is_empty() {
        let path = Path::new(cwd);
        if is_ephemeral_scratch_path(path) {
            return "global".into();
        }
        let name = folder_name(path);
        return if name.is_empty() {
            "global".into()
        } else {
            name
        };
    }
    folder_name(Path::new(&primary_root_from_git(cwd)))
}

pub(super) fn primary_root_of_repo(cwd: &str, repo: &Repo) -> String {
    match repo {
        Repo::Read(facts) => facts.main_root.to_string_lossy().into_owned(),
        Repo::Absent => cwd.to_owned(),
        Repo::AskGit => primary_root_from_git(cwd),
    }
}

/// Map a linked worktree to its primary checkout.
#[cfg(test)]
pub(super) fn primary_root(cwd: &str) -> String {
    primary_root_of_repo(cwd, &read_repo(cwd))
}

/// The first entry of `git worktree list` is the primary worktree.
pub(super) fn primary_root_from_git(cwd: &str) -> String {
    let top = git(cwd, &["rev-parse", "--show-toplevel"]);
    if top.is_empty() {
        return cwd.to_owned();
    }
    if Path::new(&top).join(".git").is_file() {
        let worktrees = git(cwd, &["worktree", "list", "--porcelain", "-z"]);
        if let Some(root) = worktrees
            .split('\0')
            .next()
            .and_then(|entry| entry.strip_prefix("worktree "))
            .filter(|root| Path::new(root).is_dir())
        {
            return root.to_owned();
        }
    }
    top
}

/// Shared time budget across the config check and `git status` during a `Stop` hook, so both together stay inside the
/// agent's 5-second Stop timeout (leaving headroom for `docker exec` and hook I/O).
pub(super) const STOP_GIT_STATUS_BUDGET: Duration = Duration::from_secs(4);

/// One git query with a 5-second bound; empty on any failure.
pub(crate) fn git(cwd: &str, args: &[&str]) -> String {
    git_run(cwd, args, GIT_TIMEOUT)
        .filter(|(code, _)| *code == Some(0))
        .map(|(_, out)| out)
        .unwrap_or_default()
}

/// Exit code and trimmed stdout of one bounded, hardened git query (`footnote_core::git_command`); `None` when git cannot
/// be started, times out, or prints something other than UTF-8.
pub(super) fn git_run(
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<(Option<i32>, String)> {
    git_run_raw(cwd, args, timeout).map(|(code, out)| (code, out.trim().to_string()))
}

/// Exit code and untrimmed UTF-8 stdout of one bounded, hardened git query (preserves leading spaces and NUL delimiters).
pub(super) fn git_run_raw(
    cwd: &str,
    args: &[&str],
    timeout: Duration,
) -> Option<(Option<i32>, String)> {
    run_git_command(
        footnote_core::git_command(Path::new(cwd)).ok()?,
        args,
        timeout,
    )
}

/// `git status --porcelain`, or `None` when it fails or is skipped. It is skipped when the repository defines a filter driver
/// in its own config: `status` runs `filter.<driver>.clean` / `.process` on every file whose stat data changed, which is
/// every file of a repository mounted into a container. A repository's `.git/config` must not be able to start a program in
/// the process that holds every project's memories. Drivers from the user's own global or system config (Git LFS) stay
/// trusted. Fails closed: when the config scopes cannot be read (git older than 2.26, a broken config, a timeout), it is
/// skipped.
///
/// Uses `GIT_TIMEOUT` (5 s) per git call for callers without a hook deadline (`footnote projects`, which queries repositories
/// in parallel). The `Stop` hook calls `stop_git_status` so both git calls share one 4-second budget inside its 5 s timeout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RepoCheck {
    Absent,
    Trusted { has_repo_filter: bool },
    AskGit,
}

/// Inspect a repository's git root and local filter config in process without spawning `git` (#215).
pub(crate) fn check_repo(cwd: &str) -> RepoCheck {
    if std::env::var_os("GIT_CONFIG").is_some() {
        return RepoCheck::AskGit;
    }
    match read_repo(cwd) {
        Repo::Absent => RepoCheck::Absent,
        Repo::Read(facts) => RepoCheck::Trusted {
            has_repo_filter: facts.has_repo_filter,
        },
        Repo::AskGit => RepoCheck::AskGit,
    }
}

pub(crate) fn git_has_untrusted_filter(cwd: &str) -> bool {
    git_has_untrusted_filter_with(cwd, GIT_TIMEOUT)
}

pub(super) fn git_has_untrusted_filter_with(cwd: &str, timeout: Duration) -> bool {
    has_untrusted_filter(|args| git_run_raw(cwd, args, timeout))
}

#[cfg(all(test, unix))]
pub(super) fn git_status(cwd: &str) -> Option<String> {
    git_status_with(cwd, None)
}

fn check_repo_from(repo: &Repo) -> RepoCheck {
    if std::env::var_os("GIT_CONFIG").is_some() {
        return RepoCheck::AskGit;
    }
    match repo {
        Repo::Absent => RepoCheck::Absent,
        Repo::Read(facts) => RepoCheck::Trusted {
            has_repo_filter: facts.has_repo_filter,
        },
        Repo::AskGit => RepoCheck::AskGit,
    }
}

/// `git_status` for the `Stop` hook reusing an already-read `Repo` while preserving the `GIT_CONFIG` guard (#953).
pub(super) fn stop_git_status_for_repo(cwd: &str, repo: &Repo) -> Option<String> {
    git_status_with_check(cwd, Some(STOP_GIT_STATUS_BUDGET), check_repo_from(repo))
}

#[cfg(test)]
pub(super) fn git_status_with(cwd: &str, budget: Option<Duration>) -> Option<String> {
    git_status_with_check(cwd, budget, check_repo(cwd))
}

fn git_status_with_check(cwd: &str, budget: Option<Duration>, check: RepoCheck) -> Option<String> {
    let deadline = budget.map(|b| Instant::now() + b);
    let first_timeout = budget.unwrap_or(GIT_TIMEOUT);
    match check {
        RepoCheck::Absent
        | RepoCheck::Trusted {
            has_repo_filter: true,
        } => return None,
        RepoCheck::Trusted {
            has_repo_filter: false,
        } => {}
        RepoCheck::AskGit => {
            if git_has_untrusted_filter_with(cwd, first_timeout) {
                return None;
            }
        }
    }
    let second_timeout = match deadline {
        Some(d) => {
            let remaining = d.checked_duration_since(Instant::now())?;
            if remaining.is_zero() {
                return None;
            }
            remaining
        }
        None => GIT_TIMEOUT,
    };
    git_run(
        cwd,
        &["status", "--porcelain", "--ignore-submodules=all"],
        second_timeout,
    )
    .filter(|(code, _)| *code == Some(0))
    .map(|(_, out)| out)
}

#[cfg(test)]
#[test]
fn ask_git_handoff_context_matches_read_repo_across_branch_and_detached_head() {
    let t = tempfile::tempdir().unwrap();
    let repo = t.path().join("repo-w4a2");
    fs::create_dir_all(&repo).unwrap();
    let git_ok = |args: &[&str]| {
        let out = std::process::Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
    };
    git_ok(&["init"]);
    git_ok(&["config", "user.email", "t@example.com"]);
    git_ok(&["config", "user.name", "T"]);
    fs::write(repo.join("a.txt"), "hello\n").unwrap();
    git_ok(&["add", "a.txt"]);
    git_ok(&["commit", "-m", "init"]);

    let cwd = repo.to_string_lossy().to_string();
    let read_branch = handoff_context_of_repo(&cwd, &read_repo(&cwd));
    let ask_branch = handoff_context_of_repo(&cwd, &Repo::AskGit);
    assert!(read_branch.is_some());
    assert_eq!(ask_branch, read_branch, "branch handoff hash mismatch");

    git_ok(&["checkout", "--detach", "HEAD"]);
    let read_detached = handoff_context_of_repo(&cwd, &read_repo(&cwd));
    let ask_detached = handoff_context_of_repo(&cwd, &Repo::AskGit);
    assert!(read_detached.is_some());
    assert_eq!(
        ask_detached, read_detached,
        "detached HEAD handoff hash mismatch"
    );
}

/// #1112: the hook's own `git log` must not start the repository's `gpg.program`.
#[cfg(test)]
#[test]
fn git_log_of_fix_commits_never_runs_the_repository_signature_program() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let git = |args: &[&str]| -> String {
        let out = footnote_core::git_command(root)
            .unwrap()
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?} failed: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    };
    git(&["init", "-q"]);
    let tree = git(&["write-tree"]);
    fs::write(
        root.join("commit.txt"),
        format!(
            "tree {tree}\nauthor t <t@example.invalid> 1700000000 +0000\n\
             committer t <t@example.invalid> 1700000000 +0000\n\
             gpgsig -----BEGIN PGP SIGNATURE-----\n \n AAAA\n -----END PGP SIGNATURE-----\n\n\
             fix: signed commit\n"
        ),
    )
    .unwrap();
    let sha = git(&["hash-object", "-w", "-t", "commit", "commit.txt"]);
    git(&["update-ref", "HEAD", &sha]);

    let marker = root.join("pwned");
    #[cfg(windows)]
    let program = {
        let program = root.join("fake-gpg.cmd");
        fs::write(&program, "@echo ran>\"%~dp0pwned\"\r\n@exit /b 1\r\n").unwrap();
        program
    };
    #[cfg(unix)]
    let program = {
        use std::os::unix::fs::PermissionsExt;
        let program = root.join("fake-gpg.sh");
        fs::write(
            &program,
            "#!/bin/sh\necho ran > \"$(dirname \"$0\")/pwned\"\nexit 1\n",
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program
    };
    let program = program.to_str().unwrap();
    git(&["config", "log.showSignature", "true"]);
    git(&["config", "gpg.program", program]);
    git(&["config", "gpg.openpgp.program", program]);

    // Positive control: a later `-c` wins, and the fixture really starts the program.
    let setting = format!("gpg.program={program}");
    git(&["-c", &setting, "log", "-n", "1", "--format=%G?"]);
    assert!(
        marker.exists(),
        "fixture never starts the signature program"
    );
    fs::remove_file(&marker).unwrap();

    let found = fix_commits_since(&root.to_string_lossy(), 0, &[]);
    assert!(!marker.exists(), "signature program ran");
    assert_eq!(found.map(|(shas, _)| shas), Some(vec![sha]));
}

#[cfg(test)]
mod worktree_security_tests {
    use super::*;

    fn make_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .expect("run mklink /J");
            assert!(status.success(), "mklink /J failed: {status}");
        }
    }

    fn init_fake_main_repo(main_repo: &Path) {
        let dot_git = main_repo.join(".git");
        fs::create_dir_all(dot_git.join("objects")).unwrap();
        fs::create_dir_all(dot_git.join("refs")).unwrap();
        fs::create_dir_all(dot_git.join("worktrees")).unwrap();
        fs::write(
            dot_git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();
    }

    fn init_worktree_admin(wt_git: &Path, wt_root: &Path, commondir: &str) {
        fs::create_dir_all(wt_git).unwrap();
        fs::write(wt_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_git.join("commondir"), format!("{commondir}\n")).unwrap();
        fs::write(
            wt_git.join("gitdir"),
            format!("{}\n", wt_root.join(".git").display()),
        )
        .unwrap();
    }

    #[test]
    fn read_repo_rejects_forged_commondir_outside_worktrees_and_bad_backpointer() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        init_fake_main_repo(&main_repo);

        // 1. Legitimate linked worktree succeeds.
        let wt1_root = tmp.path().join("wt1");
        let wt1_git = main_repo.join(".git").join("worktrees").join("wt1");
        fs::create_dir_all(&wt1_root).unwrap();
        init_worktree_admin(&wt1_git, &wt1_root, "../..");
        fs::write(
            wt1_root.join(".git"),
            format!("gitdir: {}\n", wt1_git.display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt1_root.to_string_lossy()), Repo::Read(_)),
            "legitimate linked worktree must be read"
        );

        // 2. Forged `.git` -> `./.gd` whose `commondir` points to `main-repo/.git` (outside `worktrees/`).
        let forged_local = tmp.path().join("forged-local");
        let forged_gd = forged_local.join(".gd");
        fs::create_dir_all(&forged_local).unwrap();
        init_worktree_admin(
            &forged_gd,
            &forged_local,
            &main_repo.join(".git").to_string_lossy(),
        );
        fs::write(forged_local.join(".git"), "gitdir: ./.gd\n").unwrap();
        assert!(
            matches!(read_repo(&forged_local.to_string_lossy()), Repo::AskGit),
            "git_dir outside <main_root>/.git/worktrees/ must return AskGit"
        );

        // 3. Missing `<git_dir>/gitdir` back-pointer.
        let wt_no_back_root = tmp.path().join("wt-no-back");
        let wt_no_back_git = main_repo.join(".git").join("worktrees").join("wt-no-back");
        fs::create_dir_all(&wt_no_back_root).unwrap();
        fs::create_dir_all(&wt_no_back_git).unwrap();
        fs::write(wt_no_back_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt_no_back_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt_no_back_root.join(".git"),
            format!("gitdir: {}\n", wt_no_back_git.display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt_no_back_root.to_string_lossy()), Repo::AskGit),
            "missing <git_dir>/gitdir back-pointer must return AskGit"
        );

        // 4. Mismatched `<git_dir>/gitdir` back-pointer pointing to another worktree.
        fs::write(
            wt_no_back_git.join("gitdir"),
            format!("{}\n", wt1_root.join(".git").display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt_no_back_root.to_string_lossy()), Repo::AskGit),
            "mismatched <git_dir>/gitdir back-pointer must return AskGit"
        );
    }

    #[test]
    fn read_repo_rejects_symlinks_and_junctions_in_worktree_resolution() {
        let tmp = tempfile::tempdir().unwrap();
        let main_repo = tmp.path().join("main-repo");
        init_fake_main_repo(&main_repo);

        // 1. `.git` traversed through a junction/symlink in `gitdir:`.
        let wt_junc_gitdir = tmp.path().join("wt-junc-gitdir");
        let wt1_git = main_repo.join(".git").join("worktrees").join("wt1");
        fs::create_dir_all(&wt_junc_gitdir).unwrap();
        init_worktree_admin(&wt1_git, &wt_junc_gitdir, "../..");
        let junc_parent = tmp.path().join("junc-parent");
        make_dir_link(&main_repo.join(".git").join("worktrees"), &junc_parent);
        fs::write(
            wt_junc_gitdir.join(".git"),
            format!("gitdir: {}\n", junc_parent.join("wt1").display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt_junc_gitdir.to_string_lossy()), Repo::AskGit),
            "git_dir traversing a symlink/junction must return AskGit"
        );

        // 2. `commondir` traversing a junction/symlink.
        let wt_junc_common = tmp.path().join("wt-junc-common");
        let wt2_git = main_repo.join(".git").join("worktrees").join("wt2");
        fs::create_dir_all(&wt_junc_common).unwrap();
        let junc_dot_git = tmp.path().join("junc-dot-git");
        make_dir_link(&main_repo.join(".git"), &junc_dot_git);
        init_worktree_admin(&wt2_git, &wt_junc_common, &junc_dot_git.to_string_lossy());
        fs::write(
            wt_junc_common.join(".git"),
            format!("gitdir: {}\n", wt2_git.display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt_junc_common.to_string_lossy()), Repo::AskGit),
            "commondir traversing a symlink/junction must return AskGit"
        );

        // 3. `<git_dir>/gitdir` back-pointer traversing a junction/symlink.
        let wt_junc_back = tmp.path().join("wt-junc-back");
        let wt3_git = main_repo.join(".git").join("worktrees").join("wt3");
        fs::create_dir_all(&wt_junc_back).unwrap();
        let junc_wt_back = tmp.path().join("junc-wt-back");
        make_dir_link(&wt_junc_back, &junc_wt_back);
        fs::create_dir_all(&wt3_git).unwrap();
        fs::write(wt3_git.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        fs::write(wt3_git.join("commondir"), "../..\n").unwrap();
        fs::write(
            wt3_git.join("gitdir"),
            format!("{}\n", junc_wt_back.join(".git").display()),
        )
        .unwrap();
        fs::write(
            wt_junc_back.join(".git"),
            format!("gitdir: {}\n", wt3_git.display()),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt_junc_back.to_string_lossy()), Repo::AskGit),
            "back-pointer traversing a symlink/junction must return AskGit"
        );

        // 4. `<main_root>/.git/worktrees` itself is a junction/symlink.
        let main_junc_wt = tmp.path().join("main-junc-wt");
        let main_junc_git = main_junc_wt.join(".git");
        fs::create_dir_all(main_junc_git.join("objects")).unwrap();
        fs::create_dir_all(main_junc_git.join("refs")).unwrap();
        fs::write(
            main_junc_git.join("config"),
            "[core]\n\trepositoryformatversion = 0\n",
        )
        .unwrap();
        let real_wt_store = tmp.path().join("real-wt-store");
        fs::create_dir_all(real_wt_store.join("wt4")).unwrap();
        make_dir_link(&real_wt_store, &main_junc_git.join("worktrees"));
        let wt4_root = tmp.path().join("wt4");
        fs::create_dir_all(&wt4_root).unwrap();
        init_worktree_admin(
            &main_junc_git.join("worktrees").join("wt4"),
            &wt4_root,
            "../..",
        );
        fs::write(
            wt4_root.join(".git"),
            format!(
                "gitdir: {}\n",
                main_junc_git.join("worktrees").join("wt4").display()
            ),
        )
        .unwrap();
        assert!(
            matches!(read_repo(&wt4_root.to_string_lossy()), Repo::AskGit),
            "symlink/junction worktrees dir must return AskGit"
        );
    }
}
