//! Read-only code graph function-size check with streaming SHA-256 freshness verification.

use super::Finding;
use super::ctx::Ctx;

#[cfg(feature = "code")]
use std::collections::BTreeMap;
#[cfg(feature = "code")]
use std::io::Read;
#[cfg(feature = "code")]
use std::path::Path;

#[cfg(feature = "code")]
const FUNCTION_LINES_LIMIT: i64 = 150;
#[cfg(feature = "code")]
const HASH_MAX_BYTES: u64 = 16 << 20;
#[cfg(feature = "code")]
const MAX_GRAPH_HASHES: usize = 64;

#[cfg(feature = "code")]
fn hash_regular_file(ctx: &Ctx, rel: &str) -> Option<String> {
    let abs = ctx.abs(rel)?;
    let file = footnote_core::state::open_regular_read(&abs).ok()?;
    if file.metadata().ok()?.len() > HASH_MAX_BYTES {
        return None;
    }
    let mut limited = file.take(HASH_MAX_BYTES + 1);
    let digest = footnote_core::hash_reader(&mut limited).ok()?;
    if limited.limit() == 0 {
        return None;
    }
    Some(digest)
}

#[cfg(feature = "code")]
pub(super) fn query_code_graph_at(ctx: &Ctx, db: &Path) -> (&'static str, Finding) {
    let db_meta = match std::fs::symlink_metadata(db) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return (
                "absent",
                Finding::fail(None, "no code graph found for this repository"),
            );
        }
        Err(_) => {
            return (
                "unavailable",
                Finding::fail(None, "code graph metadata could not be read"),
            );
        }
    };
    if footnote_core::is_link_meta(&db_meta)
        || !db_meta.is_file()
        || footnote_core::no_links(db).is_err()
    {
        return (
            "unavailable",
            Finding::fail(None, "code graph path is not a safe regular file"),
        );
    }
    let Ok(conn) = footnote_code::open_reader(db) else {
        return (
            "unavailable",
            Finding::fail(None, "code graph could not be opened read-only"),
        );
    };
    let Ok(mut stmt) = conn.prepare(
        "SELECT f.path, f.sha256, s.name, s.line, s.end_line
         FROM symbols s
         JOIN files f ON f.id = s.file_id
         WHERE s.kind = 'function' AND s.line IS NOT NULL AND s.end_line IS NOT NULL
         ORDER BY (s.end_line - s.line) DESC, f.path ASC, s.line ASC, s.name ASC",
    ) else {
        return (
            "unavailable",
            Finding::fail(None, "code graph schema is invalid or corrupt"),
        );
    };
    let Ok(mut rows) = stmt.query([]) else {
        return (
            "unavailable",
            Finding::fail(None, "code graph query failed"),
        );
    };

    let mut hashes: BTreeMap<String, Option<String>> = BTreeMap::new();
    let mut first_stale: Option<String> = None;
    let mut first_verified: Option<(String, String, i64)> = None;
    let mut hash_cap_hit = false;

    loop {
        let row = match rows.next() {
            Ok(Some(r)) => r,
            Ok(None) => break,
            Err(_) => {
                return ("unavailable", Finding::fail(None, "code graph read failed"));
            }
        };
        let Ok(raw_path) = row.get::<_, String>(0) else {
            continue;
        };
        let Ok(expected_sha) = row.get::<_, String>(1) else {
            continue;
        };
        let Ok(name) = row.get::<_, String>(2) else {
            continue;
        };
        let Ok(line) = row.get::<_, i64>(3) else {
            continue;
        };
        let Ok(end_line) = row.get::<_, i64>(4) else {
            continue;
        };
        if line < 1 || end_line < line {
            continue;
        }
        let path = raw_path.replace('\\', "/");
        let is_fresh = if let Some(cached) = hashes.get(&path) {
            cached.as_deref() == Some(expected_sha.as_str())
        } else {
            if hashes.len() >= MAX_GRAPH_HASHES {
                hash_cap_hit = true;
                break;
            }
            let computed = hash_regular_file(ctx, &path);
            let matches = computed.as_deref() == Some(expected_sha.as_str());
            hashes.insert(path.clone(), computed);
            matches
        };
        if !is_fresh {
            if first_stale.is_none() {
                first_stale = Some(path);
            }
            continue;
        }
        let span = end_line.saturating_sub(line).saturating_add(1);
        let ev = format!("{path}:{line}");
        if span > FUNCTION_LINES_LIMIT {
            return (
                "used",
                Finding::fail(
                    Some(ev),
                    format!("function `{name}` spans {span} lines (limit {FUNCTION_LINES_LIMIT})"),
                ),
            );
        }
        if first_verified.is_none() {
            first_verified = Some((ev, name, span));
        }
    }

    if let Some(stale_path) = first_stale {
        return (
            "used",
            Finding::fail(
                None,
                format!("code graph is stale for `{stale_path}`; re-run footnote code-index"),
            ),
        );
    }
    if hash_cap_hit {
        return (
            "used",
            Finding::fail(
                None,
                format!(
                    "code graph verification exceeded {MAX_GRAPH_HASHES} files without a verdict"
                ),
            ),
        );
    }
    if let Some((ev, name, span)) = first_verified {
        return (
            "used",
            Finding::pass(
                Some(ev),
                format!(
                    "longest verified function `{name}` spans {span} lines (limit {FUNCTION_LINES_LIMIT})"
                ),
            ),
        );
    }
    (
        "used",
        Finding::fail(None, "code graph contains no up-to-date function symbols"),
    )
}

#[cfg(feature = "code")]
pub(super) fn query_code_graph(ctx: &Ctx) -> (&'static str, Finding) {
    let Ok(db) = crate::app::resolve_code_db(&ctx.target) else {
        return (
            "absent",
            Finding::fail(None, "no code graph found for this repository"),
        );
    };
    query_code_graph_at(ctx, &db)
}

#[cfg(not(feature = "code"))]
pub(super) fn query_code_graph(_ctx: &Ctx) -> (&'static str, Finding) {
    (
        "not_built",
        Finding::fail(
            None,
            "this build has no Footnote Code, so function sizes are not measured",
        ),
    )
}

#[cfg(all(test, feature = "code"))]
mod tests {
    use super::*;

    #[test]
    fn hash_regular_file_hashes_regular_and_rejects_links_and_oversized() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("ext.rs"), "fn ext() {}\n").unwrap();
        std::fs::write(dir.path().join("main.rs"), "fn main() {}\n").unwrap();
        std::fs::create_dir(dir.path().join("folder")).unwrap();

        let huge = dir.path().join("huge.rs");
        std::fs::File::create(&huge)
            .unwrap()
            .set_len(HASH_MAX_BYTES + 1)
            .unwrap();

        let link_dir = dir.path().join("linked");
        #[cfg(unix)]
        std::os::unix::fs::symlink(outside.path(), &link_dir).unwrap();
        #[cfg(windows)]
        {
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&link_dir)
                .arg(outside.path())
                .status()
                .unwrap();
            assert!(status.success(), "mklink /J failed");
        }

        let ctx = Ctx::open(dir.path()).unwrap();
        assert_eq!(
            hash_regular_file(&ctx, "main.rs"),
            Some(footnote_core::hash(b"fn main() {}\n"))
        );
        assert_eq!(hash_regular_file(&ctx, "folder"), None);
        assert_eq!(hash_regular_file(&ctx, "huge.rs"), None);
        assert_eq!(hash_regular_file(&ctx, "linked/ext.rs"), None);
    }

    #[allow(clippy::unwrap_used)]
    fn write_test_graph_db(db: &Path, rows: &[(&str, &str, &str, i64, i64)]) {
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute_batch(
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL, sha256 TEXT NOT NULL);
             CREATE TABLE symbols (id INTEGER PRIMARY KEY, file_id INTEGER NOT NULL, kind TEXT NOT NULL, name TEXT NOT NULL, line INTEGER, end_line INTEGER);",
        )
        .unwrap();
        for (idx, (path, sha, name, line, end_line)) in rows.iter().enumerate() {
            let file_id = i64::try_from(idx + 1).unwrap();
            conn.execute(
                "INSERT INTO files (id, path, sha256) VALUES (?1, ?2, ?3)",
                rusqlite::params![file_id, path, sha],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO symbols (file_id, kind, name, line, end_line) VALUES (?1, 'function', ?2, ?3, ?4)",
                rusqlite::params![file_id, name, line, end_line],
            )
            .unwrap();
        }
    }

    #[test]
    fn query_code_graph_saturates_extreme_line_span() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let content = b"fn extreme() {}\n";
        std::fs::write(repo.join("src/extreme.rs"), content).unwrap();
        let sha = footnote_core::hash(content);
        let db = dir.path().join("code.db");
        write_test_graph_db(&db, &[("src/extreme.rs", &sha, "extreme", 1, i64::MAX)]);

        let ctx = Ctx::open(&repo).unwrap();
        let (status, finding) = query_code_graph_at(&ctx, &db);
        assert_eq!(status, "used");
        assert!(!finding.passed);
        assert_eq!(finding.evidence.as_deref(), Some("src/extreme.rs:1"));
        assert!(
            finding.detail.contains(&i64::MAX.to_string()),
            "unexpected detail: {}",
            finding.detail
        );
    }

    #[test]
    fn query_code_graph_hash_cap_hit_fails_closed_with_verified_functions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let content = b"fn ok() {}\n";
        let sha = footnote_core::hash(content);

        let paths: Vec<String> = (0..=MAX_GRAPH_HASHES)
            .map(|i| format!("src/f{i:03}.rs"))
            .collect();
        for rel in &paths {
            std::fs::write(repo.join(rel), content).unwrap();
        }
        let rows: Vec<(&str, &str, &str, i64, i64)> = paths
            .iter()
            .map(|rel| (rel.as_str(), sha.as_str(), "ok", 1, 10))
            .collect();
        let db = dir.path().join("code.db");
        write_test_graph_db(&db, &rows);

        let ctx = Ctx::open(&repo).unwrap();
        let (status, finding) = query_code_graph_at(&ctx, &db);
        assert_eq!(status, "used");
        assert!(
            !finding.passed,
            "hitting MAX_GRAPH_HASHES must not return a false PASS"
        );
        assert!(
            finding
                .detail
                .contains(&format!("exceeded {MAX_GRAPH_HASHES} files")),
            "unexpected detail: {}",
            finding.detail
        );
    }
}
