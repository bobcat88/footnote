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
        let span = end_line - line + 1;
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
}
