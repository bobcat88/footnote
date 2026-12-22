//! Stale code anchor sweep across registered project code indices.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::path::Path;

#[cfg(feature = "code")]
use footnote_code::open_reader as open_code_reader;

#[cfg(not(feature = "code"))]
fn open_code_reader(path: &Path) -> Result<rusqlite::Connection> {
    let conn =
        rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    conn.busy_timeout(std::time::Duration::from_millis(200))?;
    Ok(conn)
}

pub(super) fn norm_path_key(p: &Path) -> String {
    let s = std::path::absolute(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .replace('\\', "/");
    let s = if let Some(rest) = s.strip_prefix("//?/UNC/") {
        format!("//{rest}")
    } else {
        s.strip_prefix("//?/").unwrap_or(&s).to_string()
    };
    let s = s.trim_end_matches('/');
    if cfg!(windows) {
        s.to_ascii_lowercase()
    } else {
        s.to_string()
    }
}

/// Locate the Code Graph SQLite DB for `root` in `<state>/code/` without requiring the `code` feature (#86).
pub(super) fn find_code_db(
    state: &Path,
    root: &Path,
    explicit: Option<&Path>,
) -> Option<std::path::PathBuf> {
    if let Some(p) = explicit {
        return (footnote_core::no_links(p).is_ok() && p.is_file()).then(|| p.to_path_buf());
    }
    #[cfg(feature = "code")]
    if let Ok(direct) = crate::app::resolve_code_db_in(state, root)
        && footnote_core::no_links(&direct).is_ok()
        && direct.is_file()
    {
        return Some(direct);
    }
    let abs = std::path::absolute(root).ok()?;
    let key = footnote_core::hash(footnote_core::path_hash_key(&abs).as_bytes());
    let direct = state.join("code").join(format!("{}.db", &key[..16]));
    if footnote_core::no_links(&direct).is_ok() && direct.is_file() {
        return Some(direct);
    }
    #[cfg(windows)]
    {
        let legacy_key = footnote_core::hash(abs.to_string_lossy().as_bytes());
        let legacy = state.join("code").join(format!("{}.db", &legacy_key[..16]));
        if legacy != direct && footnote_core::no_links(&legacy).is_ok() && legacy.is_file() {
            return Some(legacy);
        }
    }
    // Fallback: match normalized `meta.root` across `<state>/code/*.db` to tolerate Windows `/` vs `\` differences.
    let target_key = norm_path_key(&abs);
    let code_dir = state.join("code");
    footnote_core::no_links(&code_dir).ok()?;
    let entries = std::fs::read_dir(&code_dir).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|x| x == "db") || footnote_core::no_links(&path).is_err() {
            continue;
        }
        let Ok(conn) = open_code_reader(&path) else {
            continue;
        };
        let Ok(stored_root) = conn.query_row("SELECT value FROM meta WHERE key='root'", [], |r| {
            r.get::<_, String>(0)
        }) else {
            continue;
        };
        if norm_path_key(Path::new(&stored_root)) == target_key {
            return Some(path);
        }
    }
    None
}

/// Read registered project `(name, root)` pairs from `<state>/projects/*.json` without spawning `git.exe` (#86).
pub(super) fn registered_project_roots(state: &Path) -> Vec<(String, std::path::PathBuf)> {
    let ignored: HashSet<String> = std::fs::read(state.join("projects-ignored.json"))
        .ok()
        .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| {
            v["names"].as_array().map(|a| {
                a.iter()
                    .filter_map(|n| n.as_str().map(footnote_memory::normalize_scope))
                    .collect()
            })
        })
        .unwrap_or_default();
    let Ok(entries) = std::fs::read_dir(state.join("projects")) else {
        return vec![];
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|x| x == "json") {
            continue;
        }
        let Some(v) = std::fs::read(&path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        let Some(name) = v["name"].as_str().map(footnote_memory::normalize_scope) else {
            continue;
        };
        if name.is_empty()
            || matches!(name.as_str(), "global" | "personal")
            || ignored.contains(&name)
        {
            continue;
        }
        let Some(root_str) = v["path"].as_str().filter(|s| !s.is_empty()) else {
            continue;
        };
        let root = std::path::PathBuf::from(root_str);
        if root.is_dir() {
            out.push((name, root));
        }
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Run the read-only stale-anchor sweeper against an explicit `--root`, `--project`, registered projects,
/// or (when `fallback_to_cwd` is true and no projects are registered) the current working directory (#86).
pub(super) fn run_stale_anchors(
    db: &Path,
    state: &Path,
    root: Option<&Path>,
    project: Option<&str>,
    code_db: Option<&Path>,
    fallback_to_cwd: bool,
) -> Result<Value> {
    if !db.exists() {
        return Ok(json!({
            "projects_checked": [],
            "counts": {
                "checked_memories": 0,
                "checked_anchors": 0,
                "stale_memories": 0,
                "stale_anchors": 0,
                "missing_paths": 0,
                "missing_symbols": 0,
                "skipped_symbols_no_graph": 0,
                "skipped_non_code": 0,
            },
            "stale": [],
            "changed": false,
            "note": "no memories yet",
        }));
    }
    let read = crate::app::open(db, false)?;
    sweep_with_conn(&read, state, root, project, code_db, fallback_to_cwd)
}

pub(super) fn sweep_with_conn(
    read: &rusqlite::Connection,
    state: &Path,
    root: Option<&Path>,
    project: Option<&str>,
    code_db: Option<&Path>,
    fallback_to_cwd: bool,
) -> Result<Value> {
    if let Some(root_path) = root {
        let abs = std::path::absolute(root_path)
            .with_context(|| format!("repository folder {}", root_path.display()))?;
        let scope = match project {
            Some(p) => footnote_memory::normalize_scope(p),
            None => {
                footnote_memory::normalize_scope(&crate::hook::project_of(&abs.to_string_lossy()))
            }
        };
        anyhow::ensure!(
            !scope.is_empty() && scope != "personal",
            "cannot resolve a valid project scope for {}",
            abs.display()
        );
        let graph_db = find_code_db(state, &abs, code_db);
        let ctx = footnote_memory::RepoAnchorContext::load(&abs, graph_db.as_deref())?;
        return footnote_memory::sweep_stale_anchors(read, &scope, &ctx);
    }

    let mut targets = registered_project_roots(state);
    if let Some(want_project) = project {
        let norm = footnote_memory::normalize_scope(want_project);
        anyhow::ensure!(
            !norm.is_empty() && norm != "personal",
            "cannot sweep stale anchors for scope {want_project:?}"
        );
        targets.retain(|(name, _)| *name == norm);
        if targets.is_empty() && fallback_to_cwd {
            let cwd = std::env::current_dir()?;
            let graph_db = find_code_db(state, &cwd, code_db);
            let ctx = footnote_memory::RepoAnchorContext::load(&cwd, graph_db.as_deref())?;
            return footnote_memory::sweep_stale_anchors(read, &norm, &ctx);
        }
    }

    if targets.is_empty() && fallback_to_cwd {
        let cwd = std::env::current_dir()?;
        let scope =
            footnote_memory::normalize_scope(&crate::hook::project_of(&cwd.to_string_lossy()));
        if !scope.is_empty() && scope != "personal" {
            let graph_db = find_code_db(state, &cwd, code_db);
            let ctx = footnote_memory::RepoAnchorContext::load(&cwd, graph_db.as_deref())?;
            return footnote_memory::sweep_stale_anchors(read, &scope, &ctx);
        }
    }

    let mut loaded: Vec<(String, footnote_memory::RepoAnchorContext)> = Vec::new();
    for (name, repo_root) in targets {
        if !repo_root.is_dir() {
            continue;
        }
        let graph_db = find_code_db(state, &repo_root, code_db);
        let ctx = footnote_memory::RepoAnchorContext::load(&repo_root, graph_db.as_deref())?;
        loaded.push((name, ctx));
    }
    let refs: Vec<(&str, &footnote_memory::RepoAnchorContext)> = loaded
        .iter()
        .map(|(name, ctx)| (name.as_str(), ctx))
        .collect();
    footnote_memory::sweep_stale_anchors_multi(read, &refs)
}

#[cfg(all(test, windows))]
mod tests {
    use super::find_code_db;

    #[test]
    fn find_code_db_matches_normalized_and_legacy_windows_hashes() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let code_dir = state.join("code");
        std::fs::create_dir_all(&code_dir).unwrap();
        let repo = tmp.path().join("MixedCaseProject");
        std::fs::create_dir_all(&repo).unwrap();
        let abs = std::path::absolute(&repo).unwrap();

        let legacy_key = footnote_core::hash(abs.to_string_lossy().as_bytes());
        let legacy_db = code_dir.join(format!("{}.db", &legacy_key[..16]));
        std::fs::write(&legacy_db, b"legacy").unwrap();
        assert_eq!(find_code_db(&state, &repo, None), Some(legacy_db));

        let norm_key = footnote_core::hash(footnote_core::path_hash_key(&abs).as_bytes());
        let norm_db = code_dir.join(format!("{}.db", &norm_key[..16]));
        std::fs::write(&norm_db, b"norm").unwrap();
        assert_eq!(find_code_db(&state, &repo, None), Some(norm_db));
    }
}
