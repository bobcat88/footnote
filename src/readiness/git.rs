//! Isolated, read-only local git inspection and `.git` gitfile validation for `footnote readiness`.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::Path;

const COMMIT_SAMPLE: usize = 20;
const GITFILE_MAX_BYTES: u64 = 4096;

const TRACKED_BUILD_DIRS: &[&str] = &[
    "node_modules",
    "__pycache__",
    ".venv",
    "venv",
    ".tox",
    ".mypy_cache",
    ".pytest_cache",
    ".next",
];

const SECRET_PATHSPECS: &[&str] = &[
    ".env",
    "*/.env",
    "*.pem",
    "*.key",
    "*.p12",
    "*.pfx",
    "id_rsa",
    "*/id_rsa",
    "id_ed25519",
    "*/id_ed25519",
];

const SCRUB_GIT_ENV: &[&str] = &[
    "GIT_DIR",
    "GIT_COMMON_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_CONFIG",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_LITERAL_PATHSPECS",
    "GIT_NOGLOB_PATHSPECS",
    "GIT_GLOB_PATHSPECS",
    "GIT_ICASE_PATHSPECS",
];

pub(super) struct GitFacts {
    pub(super) status: &'static str,
    pub(super) has_head: bool,
    pub(super) tracked_build_dirs: Option<Vec<String>>,
    pub(super) tracked_secrets: Option<Vec<String>>,
    pub(super) commits: Option<(usize, usize)>,
}

impl GitFacts {
    #[must_use]
    const fn absent() -> Self {
        Self {
            status: "absent",
            has_head: false,
            tracked_build_dirs: None,
            tracked_secrets: None,
            commits: None,
        }
    }

    #[must_use]
    const fn unavailable() -> Self {
        Self {
            status: "unavailable",
            has_head: false,
            tracked_build_dirs: None,
            tracked_secrets: None,
            commits: None,
        }
    }
}

enum GitEntryState {
    Absent,
    Valid,
    Invalid,
}

#[must_use]
pub(crate) fn is_unc_or_device_path(raw: &str) -> bool {
    let b = raw.as_bytes();
    let starts_two_seps =
        b.len() >= 2 && matches!(b[0], b'\\' | b'/') && matches!(b[1], b'\\' | b'/');
    if starts_two_seps {
        return true;
    }
    if b.get(..4)
        .is_some_and(|p| p == b"\\??\\".as_slice() || p == b"/??/".as_slice())
    {
        return true;
    }
    #[cfg(windows)]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(prefix)) = Path::new(raw).components().next() {
            match prefix.kind() {
                Prefix::UNC(..)
                | Prefix::VerbatimUNC(..)
                | Prefix::DeviceNS(..)
                | Prefix::Verbatim(..)
                | Prefix::VerbatimDisk(..) => return true,
                Prefix::Disk(_) => {}
            }
        }
    }
    false
}

fn validate_git_entry(root: &Path) -> GitEntryState {
    let git_entry = root.join(".git");
    let meta = match std::fs::symlink_metadata(&git_entry) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return GitEntryState::Absent,
        Err(_) => return GitEntryState::Invalid,
    };
    if footnote_core::is_link_meta(&meta) || footnote_core::no_links(&git_entry).is_err() {
        return GitEntryState::Invalid;
    }
    if meta.is_dir() {
        return if commondir_is_safe(&git_entry) {
            GitEntryState::Valid
        } else {
            GitEntryState::Invalid
        };
    }
    if !meta.is_file() || meta.len() > GITFILE_MAX_BYTES {
        return GitEntryState::Invalid;
    }
    let Ok(file) = footnote_core::state::open_regular_read(&git_entry) else {
        return GitEntryState::Invalid;
    };
    if !file.metadata().is_ok_and(|m| m.len() <= GITFILE_MAX_BYTES) {
        return GitEntryState::Invalid;
    }
    let mut buf = Vec::new();
    if file
        .take(GITFILE_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return GitEntryState::Invalid;
    }
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > GITFILE_MAX_BYTES || buf.contains(&0) {
        return GitEntryState::Invalid;
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        return GitEntryState::Invalid;
    };
    let first_line = text.split('\n').next().unwrap_or("").trim_end_matches('\r');
    let Some(raw_target) = first_line.strip_prefix("gitdir:") else {
        return GitEntryState::Invalid;
    };
    let raw_target = raw_target.trim();
    if raw_target.is_empty() || is_unc_or_device_path(raw_target) {
        return GitEntryState::Invalid;
    }
    let target_path = Path::new(raw_target);
    let resolved = if target_path.is_absolute() {
        target_path.to_path_buf()
    } else {
        root.join(target_path)
    };
    if footnote_core::no_links(&resolved).is_err() {
        return GitEntryState::Invalid;
    }
    let Ok(dir_meta) = std::fs::symlink_metadata(&resolved) else {
        return GitEntryState::Invalid;
    };
    if !dir_meta.is_dir() || footnote_core::is_link_meta(&dir_meta) {
        return GitEntryState::Invalid;
    }
    if !commondir_is_safe(&resolved) {
        return GitEntryState::Invalid;
    }
    GitEntryState::Valid
}

/// A linked worktree's git dir may name its shared dir in `<gitdir>/commondir`: refuse UNC/device paths and links there too (#766).
fn commondir_is_safe(gitdir: &Path) -> bool {
    let path = gitdir.join("commondir");
    if footnote_core::no_links(&path).is_err() {
        return false;
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(m) => m,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    if !meta.is_file() || meta.len() > GITFILE_MAX_BYTES || footnote_core::is_link_meta(&meta) {
        return false;
    }
    let Ok(file) = footnote_core::state::open_regular_read(&path) else {
        return false;
    };
    if !file.metadata().is_ok_and(|m| m.len() <= GITFILE_MAX_BYTES) {
        return false;
    }
    let mut buf = Vec::new();
    if file
        .take(GITFILE_MAX_BYTES + 1)
        .read_to_end(&mut buf)
        .is_err()
    {
        return false;
    }
    if u64::try_from(buf.len()).unwrap_or(u64::MAX) > GITFILE_MAX_BYTES || buf.contains(&0) {
        return false;
    }
    let Ok(text) = std::str::from_utf8(&buf) else {
        return false;
    };
    let raw = text.lines().next().unwrap_or("").trim();
    if raw.is_empty() || is_unc_or_device_path(raw) {
        return false;
    }
    let target = gitdir.join(raw);
    footnote_core::no_links(&target).is_ok()
        && std::fs::symlink_metadata(&target)
            .is_ok_and(|m| m.is_dir() && !footnote_core::is_link_meta(&m))
}

fn run_git(root: &Path, args: &[&str]) -> Option<(Option<i32>, String)> {
    let mut cmd = footnote_core::git_command(root).ok()?;
    cmd.args([
        "--no-pager",
        "-c",
        "core.quotePath=false",
        "--git-dir=.git",
        "--work-tree=.",
    ]);
    for key in SCRUB_GIT_ENV {
        cmd.env_remove(key);
    }
    cmd.env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_ALLOW_PROTOCOL", "");
    crate::git_query::run_git_command(cmd, args, crate::git_query::GIT_TIMEOUT)
}

#[must_use]
fn is_tracked_build_dir(dir: &str) -> bool {
    let norm = dir.trim_end_matches('/');
    if norm == "target" || norm.starts_with("target/") {
        return true;
    }
    norm.split('/').any(|seg| TRACKED_BUILD_DIRS.contains(&seg))
}

#[must_use]
pub(super) fn is_conventional(subject: &str) -> bool {
    let Some((prefix, summary)) = subject.split_once(": ") else {
        return false;
    };
    if summary.trim().is_empty() {
        return false;
    }
    let prefix = prefix.strip_suffix('!').unwrap_or(prefix);
    let ty = if let Some((t, rest)) = prefix.split_once('(') {
        let Some(scope) = rest.strip_suffix(')') else {
            return false;
        };
        if scope.is_empty() || scope.contains('(') || scope.contains(')') {
            return false;
        }
        t
    } else {
        prefix
    };
    matches!(
        ty,
        "feat"
            | "fix"
            | "docs"
            | "style"
            | "refactor"
            | "perf"
            | "test"
            | "build"
            | "ci"
            | "chore"
            | "revert"
    )
}

pub(super) fn load_git_facts(root: &Path) -> GitFacts {
    match validate_git_entry(root) {
        GitEntryState::Absent => return GitFacts::absent(),
        GitEntryState::Invalid => return GitFacts::unavailable(),
        GitEntryState::Valid => {}
    }
    let has_head = match run_git(root, &["rev-parse", "--verify", "--quiet", "HEAD"]) {
        Some((Some(0), _)) => true,
        Some((Some(1), _)) => false,
        _ => return GitFacts::unavailable(),
    };

    let (tracked_build_dirs, tracked_secrets, commits) = if has_head {
        // The three reads are independent and each one is a process start, so they run at once (#955). Each one's
        // result is as before; only the wait overlaps.
        let secrets = || {
            let mut secret_args = vec!["ls-files", "--"];
            secret_args.extend_from_slice(SECRET_PATHSPECS);
            run_git(root, &secret_args)
                .filter(|(code, _)| *code == Some(0))
                .map(|(_, out)| {
                    let mut list: Vec<String> = out
                        .lines()
                        .map(|l| l.trim().replace('\\', "/"))
                        .filter(|l| !l.is_empty())
                        .collect();
                    list.sort();
                    list.dedup();
                    list
                })
        };
        let dirs = || {
            run_git(root, &["ls-tree", "-r", "-d", "--name-only", "HEAD"])
                .filter(|(code, _)| *code == Some(0))
                .map(|(_, out)| {
                    let mut found = BTreeSet::new();
                    for line in out.lines() {
                        let norm = line.trim().replace('\\', "/");
                        if !norm.is_empty() && is_tracked_build_dir(&norm) {
                            found.insert(norm);
                        }
                    }
                    found.into_iter().collect::<Vec<String>>()
                })
        };
        let log = || {
            let sample = COMMIT_SAMPLE.to_string();
            run_git(
                root,
                &[
                    "log",
                    "-n",
                    &sample,
                    "--no-merges",
                    "--no-show-signature",
                    "--format=%s",
                    "HEAD",
                ],
            )
            .filter(|(code, _)| *code == Some(0))
            .map(|(_, out)| {
                let subjects: Vec<&str> = out.lines().filter(|l| !l.trim().is_empty()).collect();
                let valid = subjects.iter().filter(|s| is_conventional(s)).count();
                (valid, subjects.len())
            })
        };
        std::thread::scope(|scope| {
            let secrets = scope.spawn(secrets);
            let dirs = scope.spawn(dirs);
            // A read that panicked is a read that gave no answer, as one that failed to run.
            let log = log();
            (
                dirs.join().unwrap_or(None),
                secrets.join().unwrap_or(None),
                log,
            )
        })
    } else {
        (None, None, Some((0, 0)))
    };

    GitFacts {
        status: "ok",
        has_head,
        tracked_build_dirs,
        tracked_secrets,
        commits,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_dir_link(target: &Path, link: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, link).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
    }

    #[test]
    fn commondir_is_safe_enforces_no_links_and_bounded_reads() {
        let dir = tempfile::tempdir().unwrap();
        let common = dir.path().join("common");
        let gitdir = dir.path().join("wt-git");
        std::fs::create_dir_all(&common).unwrap();
        std::fs::create_dir_all(&gitdir).unwrap();

        // Absent commondir is allowed.
        assert!(commondir_is_safe(&gitdir));

        // Valid regular commondir pointing to a real directory is allowed.
        std::fs::write(gitdir.join("commondir"), "../common\n").unwrap();
        assert!(commondir_is_safe(&gitdir));

        // Linked gitdir ancestor is rejected even if commondir exists.
        let linked_gitdir = dir.path().join("linked-git");
        make_dir_link(&gitdir, &linked_gitdir);
        assert!(!commondir_is_safe(&linked_gitdir));

        // Oversized commondir (> GITFILE_MAX_BYTES) is rejected.
        let huge = format!("../common\n{}", " ".repeat(GITFILE_MAX_BYTES as usize));
        std::fs::write(gitdir.join("commondir"), huge).unwrap();
        assert!(!commondir_is_safe(&gitdir));

        // NUL byte in commondir is rejected.
        std::fs::write(gitdir.join("commondir"), b"../common\n\0").unwrap();
        assert!(!commondir_is_safe(&gitdir));

        // Non-file commondir (directory) is rejected.
        std::fs::remove_file(gitdir.join("commondir")).unwrap();
        std::fs::create_dir(gitdir.join("commondir")).unwrap();
        assert!(!commondir_is_safe(&gitdir));
    }

    #[test]
    fn validate_git_entry_opens_regular_gitfile_and_rejects_oversized_or_links() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let real_git = dir.path().join("real-git");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&real_git).unwrap();

        assert!(matches!(validate_git_entry(&repo), GitEntryState::Absent));

        std::fs::write(
            repo.join(".git"),
            format!("gitdir: {}\n", real_git.display()),
        )
        .unwrap();
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Valid));

        // Oversized gitfile is rejected.
        let huge = format!(
            "gitdir: {}\n{}",
            real_git.display(),
            " ".repeat(GITFILE_MAX_BYTES as usize)
        );
        std::fs::write(repo.join(".git"), huge).unwrap();
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Invalid));

        // Linked repo root rejects `.git`.
        std::fs::write(
            repo.join(".git"),
            format!("gitdir: {}\n", real_git.display()),
        )
        .unwrap();
        let linked_repo = dir.path().join("linked-repo");
        make_dir_link(&repo, &linked_repo);
        assert!(matches!(
            validate_git_entry(&linked_repo),
            GitEntryState::Invalid
        ));
    }

    #[test]
    fn validate_git_entry_checks_commondir_for_regular_git_directory() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let git_dir = repo.join(".git");
        let common = dir.path().join("common");
        std::fs::create_dir_all(&git_dir).unwrap();
        std::fs::create_dir_all(&common).unwrap();

        // Regular .git directory without commondir is valid.
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Valid));

        // Regular .git directory with valid commondir is valid.
        std::fs::write(git_dir.join("commondir"), "../../common\n").unwrap();
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Valid));

        // Regular .git directory with unsafe UNC/device commondir is rejected.
        std::fs::write(git_dir.join("commondir"), r"\\server\share\common").unwrap();
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Invalid));

        // Regular .git directory with symlink/junction commondir target is rejected.
        let linked_common = dir.path().join("linked-common");
        make_dir_link(&common, &linked_common);
        std::fs::write(git_dir.join("commondir"), "../../linked-common\n").unwrap();
        assert!(matches!(validate_git_entry(&repo), GitEntryState::Invalid));
    }
}
