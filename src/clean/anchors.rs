//! Stale code anchor sweep across registered project code indices.
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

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

/// Build a normalized `meta.root -> db_path` index across `<state>/code/*.db` once per sweep on first miss.
fn build_code_db_index(state: &Path) -> HashMap<String, PathBuf> {
    let mut index = HashMap::new();
    let code_dir = state.join("code");
    if footnote_core::no_links(&code_dir).is_err() {
        return index;
    }
    let Ok(entries) = std::fs::read_dir(&code_dir) else {
        return index;
    };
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
        index
            .entry(norm_path_key(Path::new(&stored_root)))
            .or_insert(path);
    }
    index
}

fn find_code_db_with_index(
    state: &Path,
    root: &Path,
    explicit: Option<&Path>,
    fallback_index: &mut Option<HashMap<String, PathBuf>>,
) -> Option<PathBuf> {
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
    let index = fallback_index.get_or_insert_with(|| build_code_db_index(state));
    index.get(&target_key).cloned()
}

/// Locate the Code Graph SQLite DB for `root` in `<state>/code/` without requiring the `code` feature (#86).
#[cfg(all(test, windows))]
pub(super) fn find_code_db(state: &Path, root: &Path, explicit: Option<&Path>) -> Option<PathBuf> {
    find_code_db_with_index(state, root, explicit, &mut None)
}

fn load_anchor_context(
    state: &Path,
    root: &Path,
    code_db: Option<&Path>,
    fallback_index: &mut Option<HashMap<String, PathBuf>>,
) -> Result<footnote_memory::RepoAnchorContext> {
    let graph_db = find_code_db_with_index(state, root, code_db, fallback_index);
    footnote_memory::RepoAnchorContext::load(root, graph_db.as_deref())
}

/// Read registered project `(name, root)` pairs from `<state>/projects/*.json` without spawning `git.exe` (#86).
pub(super) fn registered_project_roots(state: &Path) -> Vec<(String, std::path::PathBuf)> {
    let ignored: HashSet<String> =
        footnote_core::bounded_read(&state.join("projects-ignored.json"))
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
    let projects_dir = state.join("projects");
    if footnote_core::no_links(&projects_dir).is_err() {
        return vec![];
    }
    let Ok(entries) = std::fs::read_dir(&projects_dir) else {
        return vec![];
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.extension().is_some_and(|x| x == "json") {
            continue;
        }
        let Some(v) = footnote_core::bounded_read(&path)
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
    let sealed = crate::session_context::encrypted_store(db)
        || footnote_search::store::is_encrypted_conn(&read);
    let mut out = sweep_with_conn(&read, state, root, project, code_db, fallback_to_cwd)?;
    if sealed {
        out["stale"] = json!([]);
    }
    Ok(out)
}

pub(super) fn sweep_with_conn(
    read: &rusqlite::Connection,
    state: &Path,
    root: Option<&Path>,
    project: Option<&str>,
    code_db: Option<&Path>,
    fallback_to_cwd: bool,
) -> Result<Value> {
    let mut fallback_index = None;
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
        let ctx = load_anchor_context(state, &abs, code_db, &mut fallback_index)?;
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
            let ctx = load_anchor_context(state, &cwd, code_db, &mut fallback_index)?;
            return footnote_memory::sweep_stale_anchors(read, &norm, &ctx);
        }
    }

    if targets.is_empty() && fallback_to_cwd {
        let cwd = std::env::current_dir()?;
        let scope =
            footnote_memory::normalize_scope(&crate::hook::project_of(&cwd.to_string_lossy()));
        if !scope.is_empty() && scope != "personal" {
            let ctx = load_anchor_context(state, &cwd, code_db, &mut fallback_index)?;
            return footnote_memory::sweep_stale_anchors(read, &scope, &ctx);
        }
    }

    let mut loaded: Vec<(String, footnote_memory::RepoAnchorContext)> = Vec::new();
    for (name, repo_root) in targets {
        if !repo_root.is_dir() {
            continue;
        }
        let ctx = load_anchor_context(state, &repo_root, code_db, &mut fallback_index)?;
        loaded.push((name, ctx));
    }
    let refs: Vec<(&str, &footnote_memory::RepoAnchorContext)> = loaded
        .iter()
        .map(|(name, ctx)| (name.as_str(), ctx))
        .collect();
    footnote_memory::sweep_stale_anchors_multi(read, &refs)
}

#[cfg(test)]
mod tests {
    use super::find_code_db_with_index;

    #[test]
    fn find_code_db_lazy_index_is_built_once_on_first_miss() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let code_dir = state.join("code");
        std::fs::create_dir_all(&code_dir).unwrap();
        let repo_a = tmp.path().join("RepoA");
        let repo_b = tmp.path().join("RepoB");
        std::fs::create_dir_all(&repo_a).unwrap();
        std::fs::create_dir_all(&repo_b).unwrap();

        let db_a = code_dir.join("custom-a.db");
        let conn = rusqlite::Connection::open(&db_a).unwrap();
        conn.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)", [])
            .unwrap();
        conn.execute(
            "INSERT INTO meta (key, value) VALUES ('root', ?1)",
            [repo_a.to_string_lossy().as_ref()],
        )
        .unwrap();
        drop(conn);

        let mut index = None;
        assert_eq!(
            find_code_db_with_index(&state, &repo_a, None, &mut index),
            Some(db_a.clone())
        );
        assert!(index.is_some(), "index should be populated on first miss");

        // Adding a new DB afterwards does not trigger another directory scan while reusing `index`.
        let db_b = code_dir.join("custom-b.db");
        let conn_b = rusqlite::Connection::open(&db_b).unwrap();
        conn_b
            .execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)", [])
            .unwrap();
        conn_b
            .execute(
                "INSERT INTO meta (key, value) VALUES ('root', ?1)",
                [repo_b.to_string_lossy().as_ref()],
            )
            .unwrap();
        drop(conn_b);
        assert_eq!(
            find_code_db_with_index(&state, &repo_b, None, &mut index),
            None,
            "reuses cached index instead of rescanning code dir"
        );
    }

    #[cfg(windows)]
    #[test]
    fn find_code_db_matches_normalized_and_legacy_windows_hashes() {
        use super::find_code_db;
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

    #[test]
    fn registered_project_roots_refuses_links_and_oversized_files() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("real-state");
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(real.join("projects")).unwrap();
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::write(
            real.join("projects/demo.json"),
            serde_json::json!({"name": "demo", "path": repo.to_string_lossy()}).to_string(),
        )
        .unwrap();
        assert_eq!(
            super::registered_project_roots(&real),
            vec![("demo".to_string(), repo.clone())]
        );

        let linked = tmp.path().join("linked-state");
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&linked)
                .arg(&real)
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&real, &linked).unwrap();
        }
        assert!(super::registered_project_roots(&linked).is_empty());

        // Oversized project file and oversized ignored file are skipped cleanly.
        let big = std::fs::File::create(real.join("projects/huge.json")).unwrap();
        big.set_len(footnote_core::MAX_FILE + 1).unwrap();
        let big_ign = std::fs::File::create(real.join("projects-ignored.json")).unwrap();
        big_ign.set_len(footnote_core::MAX_FILE + 1).unwrap();
        assert_eq!(
            super::registered_project_roots(&real),
            vec![("demo".to_string(), repo)]
        );
    }

    #[cfg(all(feature = "encryption", windows))]
    #[test]
    fn run_stale_anchors_redacts_stale_entries_for_sealed_store() {
        let tmp = tempfile::tempdir().unwrap();
        let state = tmp.path().join("state");
        let store = crate::session_context::EncryptedStore::create(&state).unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let mut conn = crate::app::open(&store.db, true).unwrap();
        let items = serde_json::json!([{
            "text": "Sealed anchor secret text for regression test.",
            "scope": "alpha",
            "kind": "fact",
            "tags": [],
            "anchors": ["src/missing.rs"]
        }]);
        crate::memory::remember(&mut conn, &items, &[], "cli").unwrap();
        drop(conn);

        let report =
            super::run_stale_anchors(&store.db, &state, Some(&repo), Some("alpha"), None, false)
                .unwrap();
        assert_eq!(report["counts"]["stale_memories"], 1, "{report}");
        assert_eq!(report["stale"], serde_json::json!([]), "{report}");
    }
}
