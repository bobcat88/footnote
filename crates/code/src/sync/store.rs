//! Sidecar SQLite facts store (`Store`) and shared cross-project cache (`GlobalCache`).

use super::freshness::{count_bytes_read, count_deserialized, count_parsed, count_queried};
use super::lock::{is_busy, read_blob, remove_sqlite_files};
use super::{
    COMPILER_VERSION, FACTS_VERSION, GLOBAL_CACHE_BUSY, GLOBAL_CACHE_MACROS_PRUNE_AT,
    GLOBAL_CACHE_MAX_MACROS, GLOBAL_CACHE_MAX_ROWS, GLOBAL_CACHE_PRUNE_AT, GLOBAL_CACHE_WRITE_BUSY,
    INLINE_BUSY, STORE_BUSY, facts_path, global_facts_path,
};
use crate::scip;
use crate::ts::{self, FactsCache, FileFacts, Seen};
use anyhow::Result;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

// ---------------------------------------------------------------------------------------------------------------------
// The facts store.

/// Best-effort content-addressed L2 cache (`shared.facts-cache`) shared across worktrees and clones.
pub(super) struct GlobalCache {
    pub(super) c: Connection,
}

impl GlobalCache {
    fn open(db: &Path) -> Option<Self> {
        let path = global_facts_path(db)?;
        if footnote_core::no_links(&path).is_err() {
            return None;
        }
        match Self::open_once(&path) {
            Ok(g) => Some(g),
            Err(e)
                if matches!(
                    e.downcast_ref::<rusqlite::Error>()
                        .and_then(rusqlite::Error::sqlite_error_code),
                    Some(ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase)
                ) =>
            {
                remove_sqlite_files(&path);
                if footnote_core::no_links(&path).is_err() {
                    return None;
                }
                Self::open_once(&path).ok()
            }
            Err(_) => None,
        }
    }

    fn open_once(path: &Path) -> Result<Self> {
        let mut c = Connection::open(path)?;
        c.busy_timeout(GLOBAL_CACHE_BUSY)?;
        c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        crate::query::tune(&c);
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let facts_ok = tx
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                r.get::<_, String>(0)
            })
            .optional()?
            .as_deref()
            == Some(FACTS_VERSION);
        if !facts_ok {
            tx.execute_batch("DROP TABLE IF EXISTS facts; DROP TABLE IF EXISTS macros;")?;
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts(
               lang TEXT NOT NULL, sha TEXT NOT NULL, fp TEXT NOT NULL,
               body BLOB NOT NULL, last_used INTEGER NOT NULL,
               PRIMARY KEY(lang, sha, fp)
             );
             CREATE INDEX IF NOT EXISTS facts_last_used ON facts(last_used);
             CREATE TABLE IF NOT EXISTS macros(
               sha TEXT NOT NULL PRIMARY KEY, body BLOB NOT NULL, last_used INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS macros_last_used ON macros(last_used);",
        )?;
        for probe in [
            "SELECT lang, sha, fp, body, last_used FROM facts LIMIT 0",
            "SELECT sha, body, last_used FROM macros LIMIT 0",
        ] {
            tx.prepare(probe)?;
        }
        if !facts_ok {
            tx.execute(
                "INSERT OR REPLACE INTO meta VALUES('version', ?1)",
                [FACTS_VERSION],
            )?;
        }
        tx.commit()?;
        Ok(Self { c })
    }

    fn facts(&self, lang: &str, sha: &str, fp: &str) -> Option<Vec<u8>> {
        read_blob(
            &self.c,
            "SELECT body FROM facts WHERE lang = ?1 AND sha = ?2 AND fp = ?3",
            &[lang, sha, fp],
            <[u8]>::to_vec,
        )
    }

    fn macros(&self, sha: &str) -> Option<Vec<u8>> {
        read_blob(
            &self.c,
            "SELECT body FROM macros WHERE sha = ?1",
            &[sha],
            <[u8]>::to_vec,
        )
    }

    const FACTS_BATCH_QUERY: &str = "SELECT sha, fp, body FROM facts WHERE lang = ?1 AND sha IN (SELECT value FROM json_each(?2))";

    fn facts_batch<'a>(
        &self,
        keys: &[(&'a str, &'a str, &'a str)],
    ) -> HashMap<(&'a str, &'a str, &'a str), Vec<u8>> {
        let mut out = HashMap::new();
        if keys.is_empty() {
            return out;
        }
        // Group by lang so SQLite probes PRIMARY KEY(lang, sha, fp) instead of scanning `facts`.
        let mut by_lang: HashMap<&'a str, HashMap<&'a str, smallvec::SmallVec<[&'a str; 1]>>> =
            HashMap::new();
        for &(lang, sha, fp) in keys {
            let fps = by_lang.entry(lang).or_default().entry(sha).or_default();
            if !fps.contains(&fp) {
                fps.push(fp);
            }
        }
        let Ok(mut stmt) = self.c.prepare_cached(Self::FACTS_BATCH_QUERY) else {
            return out;
        };
        for (lang, by_sha) in by_lang {
            let shas: Vec<&str> = by_sha.keys().copied().collect();
            for chunk in shas.chunks(500) {
                let Ok(json) = serde_json::to_string(chunk) else {
                    continue;
                };
                let Ok(rows) = stmt.query_map(params![lang, json], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Vec<u8>>(2)?,
                    ))
                }) else {
                    continue;
                };
                for row in rows.flatten() {
                    let (sha, fp, body) = row;
                    if let Some((&sha_key, fps)) = by_sha.get_key_value(sha.as_str())
                        && let Some(&fp_key) = fps.iter().find(|&&cand| cand == fp.as_str())
                    {
                        out.insert((lang, sha_key, fp_key), body);
                    }
                }
            }
        }
        out
    }

    fn macros_batch<'a>(&self, shas: &[&'a str]) -> HashMap<&'a str, Vec<u8>> {
        let mut out = HashMap::new();
        if shas.is_empty() {
            return out;
        }
        let lookup: HashSet<&'a str> = shas.iter().copied().collect();
        for chunk in shas.chunks(500) {
            let Ok(json) = serde_json::to_string(chunk) else {
                continue;
            };
            let Ok(mut stmt) = self.c.prepare(
                "SELECT sha, body FROM macros WHERE sha IN (SELECT value FROM json_each(?1))",
            ) else {
                continue;
            };
            let Ok(rows) = stmt.query_map([json], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?))
            }) else {
                continue;
            };
            for row in rows.flatten() {
                let (sha, body) = row;
                if let Some(&k) = lookup.get(sha.as_str()) {
                    out.insert(k, body);
                }
            }
        }
        out
    }

    pub(super) fn prune_table(
        tx: &rusqlite::Transaction<'_>,
        table: &str,
        max_rows: usize,
        prune_at: usize,
    ) -> rusqlite::Result<()> {
        let count: i64 =
            tx.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
        let excess = usize::try_from(count).unwrap_or(0);
        if excess > prune_at {
            let drop_n = i64::try_from(excess - max_rows).unwrap_or(i64::MAX);
            tx.execute(
                &format!(
                    "DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table} ORDER BY last_used ASC LIMIT ?1)"
                ),
                [drop_n],
            )?;
        }
        Ok(())
    }

    fn commit(
        &mut self,
        facts: Vec<(&'static str, String, String, Vec<u8>)>,
        macros: Vec<(String, Vec<u8>)>,
        touched_facts: Vec<(&'static str, String, String)>,
        touched_macros: Vec<String>,
    ) -> Result<()> {
        if facts.is_empty()
            && macros.is_empty()
            && touched_facts.is_empty()
            && touched_macros.is_empty()
        {
            return Ok(());
        }
        self.c.busy_timeout(GLOBAL_CACHE_WRITE_BUSY)?;
        let now = footnote_core::now_secs_i64();
        let tx = self.c.transaction()?;
        let wrote_facts = !facts.is_empty();
        let wrote_macros = !macros.is_empty();
        if wrote_facts {
            let mut add = tx.prepare(
                "INSERT OR REPLACE INTO facts(lang, sha, fp, body, last_used) VALUES(?1, ?2, ?3, ?4, ?5)",
            )?;
            for (lang, sha, fp, body) in facts {
                add.execute(params![lang, sha, fp, body, now])?;
            }
        }
        if wrote_macros {
            let mut add = tx.prepare(
                "INSERT OR REPLACE INTO macros(sha, body, last_used) VALUES(?1, ?2, ?3)",
            )?;
            for (sha, body) in macros {
                add.execute(params![sha, body, now])?;
            }
        }
        if !touched_facts.is_empty() {
            let mut bump = tx.prepare(
                "UPDATE facts SET last_used = ?1 WHERE lang = ?2 AND sha = ?3 AND fp = ?4",
            )?;
            for (lang, sha, fp) in touched_facts {
                bump.execute(params![now, lang, sha, fp])?;
            }
        }
        if !touched_macros.is_empty() {
            let mut bump = tx.prepare("UPDATE macros SET last_used = ?1 WHERE sha = ?2")?;
            for sha in touched_macros {
                bump.execute(params![now, sha])?;
            }
        }
        if wrote_facts {
            Self::prune_table(&tx, "facts", GLOBAL_CACHE_MAX_ROWS, GLOBAL_CACHE_PRUNE_AT)?;
        }
        if wrote_macros {
            Self::prune_table(
                &tx,
                "macros",
                GLOBAL_CACHE_MAX_MACROS,
                GLOBAL_CACHE_MACROS_PRUNE_AT,
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------------------------------------
// Reclaiming a store no build reads any more (`footnote gc`).

/// On `Freshness` only because it is a public type of `sync`: `Store` itself is private to this crate.
impl super::Freshness {
    /// Bytes the facts store at `facts` gives back when another release wrote its parser facts: its `facts` and `macros`
    /// tables, which the next open would drop anyway. `compiler` documents have their own version and stay. With `apply`,
    /// drop and vacuum, and report the bytes the file lost. `None` when there is nothing to reclaim. The caller holds the
    /// graph's lock when `apply` is set.
    pub fn compact_stale_facts(facts: &Path, apply: bool) -> Result<Option<u64>> {
        footnote_core::no_links(facts)?;
        let size = || {
            let mut wal = facts.as_os_str().to_os_string();
            wal.push("-wal");
            [facts.to_path_buf(), PathBuf::from(wal)]
                .iter()
                .filter_map(|p| std::fs::metadata(p).ok())
                .map(|m| m.len())
                .sum::<u64>()
        };
        let before = size();
        let flags = if apply {
            OpenFlags::SQLITE_OPEN_READ_WRITE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        };
        let c = Connection::open_with_flags(facts, flags)?;
        c.busy_timeout(INLINE_BUSY)?;
        let version: Option<String> = c
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                r.get(0)
            })
            .optional()?;
        if version.is_none_or(|v| v == FACTS_VERSION) {
            return Ok(None);
        }
        let number = |sql: &str| -> rusqlite::Result<i64> { c.query_row(sql, [], |r| r.get(0)) };
        let mut reclaimable = number("PRAGMA freelist_count")? * number("PRAGMA page_size")?;
        for table in ["facts", "macros"] {
            if c.table_exists(None, table)? {
                reclaimable += number(&format!(
                    "SELECT COALESCE(SUM(length(body)), 0) FROM {table}"
                ))?;
            }
        }
        let reclaimable = u64::try_from(reclaimable).unwrap_or(0);
        if reclaimable == 0 {
            return Ok(None);
        }
        if !apply {
            return Ok(Some(reclaimable));
        }
        c.execute_batch(
            "DROP TABLE IF EXISTS facts; DROP TABLE IF EXISTS macros; VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        )?;
        drop(c);
        Ok(Some(before.saturating_sub(size())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_open_upgrades_shared_facts_cache_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.facts-cache");
        let cache = GlobalCache::open_once(&path).unwrap();
        cache
            .c
            .execute_batch(
                "UPDATE meta SET value = 'old' WHERE key = 'version';
             INSERT INTO facts VALUES('rust', 'old', 'fp', X'00', 0);",
            )
            .unwrap();

        let workers = 8;
        let start = std::sync::Barrier::new(workers);
        std::thread::scope(|scope| {
            for worker in 0..workers {
                let (start, path) = (&start, &path);
                scope.spawn(move || {
                    start.wait();
                    let cache = GlobalCache::open_once(path).unwrap();
                    cache
                        .c
                        .execute(
                            "INSERT INTO facts VALUES('rust', ?1, 'fp', X'01', 0)",
                            [worker.to_string()],
                        )
                        .unwrap();
                });
            }
        });

        let version: String = cache
            .c
            .query_row("SELECT value FROM meta WHERE key = 'version'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, FACTS_VERSION);
        assert!(cache.facts("rust", "old", "fp").is_none());
        for worker in 0..workers {
            assert_eq!(
                cache.facts("rust", &worker.to_string(), "fp"),
                Some(vec![1])
            );
        }
    }

    #[test]
    fn failed_shared_cache_upgrade_leaves_old_facts_intact() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let path = dir.path().join("shared.facts-cache");
        let cache = GlobalCache::open_once(&path).unwrap();
        cache
            .c
            .execute_batch(
                "UPDATE meta SET value = 'old' WHERE key = 'version';
             INSERT INTO facts VALUES('rust', 'old', 'fp', X'01', 0);
             DROP TABLE macros;
             CREATE VIEW macros AS SELECT 1;",
            )
            .unwrap();
        drop(cache);

        // DROP TABLE macros fails with SQLITE_ERROR after the facts drop.
        assert!(GlobalCache::open(&db).is_none());
        let c = Connection::open(&path).unwrap();
        let old_body: Vec<u8> = c
            .query_row("SELECT body FROM facts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(old_body, [1]);
    }

    #[test]
    fn compacting_a_stale_store_keeps_compiler_documents() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let facts = facts_path(&db);
        drop(Store::open(&db, false).unwrap());
        let c = Connection::open(&facts).unwrap();
        c.execute_batch(
            "INSERT INTO facts VALUES('a', 's', 'f', zeroblob(100000));
             INSERT INTO compiler VALUES('a', 's', X'01');",
        )
        .unwrap();
        let compact = |apply| super::super::Freshness::compact_stale_facts(&facts, apply).unwrap();
        assert_eq!(compact(true), None, "a current store is left alone");
        c.execute_batch("UPDATE meta SET value = 'old' WHERE key = 'version'")
            .unwrap();
        assert!(compact(false).unwrap() >= 100_000);
        assert!(
            c.table_exists(None, "facts").unwrap(),
            "dry run changes nothing"
        );
        drop(c);
        assert!(compact(true).unwrap() > 0);
        let c = Connection::open(&facts).unwrap();
        assert!(!c.table_exists(None, "facts").unwrap());
        assert!(!c.table_exists(None, "macros").unwrap());
        let kept: i64 = c
            .query_row("SELECT count(*) FROM compiler", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1);
    }

    #[test]
    fn open_rejects_symlinked_facts_sidecar() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let target = dir.path().join("target.facts");
        let store = Store::open(&db, false).unwrap();
        drop(store);
        std::fs::rename(facts_path(&db), &target).unwrap();

        let link = facts_path(&db);
        #[cfg(windows)]
        let linked = std::os::windows::fs::symlink_file(&target, &link).is_ok();
        #[cfg(unix)]
        let linked = std::os::unix::fs::symlink(&target, &link).is_ok();
        if !linked {
            return;
        }

        assert!(Store::open_once(&db, false, STORE_BUSY).is_err());
        assert!(Store::open(&db, false).is_err());
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "open must reject symlink without deleting it"
        );
    }

    #[test]
    fn preload_budget_falls_back_to_keyed_point_lookups() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let facts_a = FileFacts::default();
        let macros_a = vec![("FLAG_A".to_string(), Some(true))];
        let macros_b = vec![("FLAG_B".to_string(), Some(false))];
        {
            let mut writer = Store::open(&db, false).unwrap();
            writer.put_facts("src/a.rs", "sha-a", "fp-a", &facts_a);
            writer.put_macros("src/a.rs", "sha-a", &macros_a);
            writer.put_macros("src/b.rs", "sha-b", &macros_b);
            writer
                .commit(&[
                    Seen {
                        path: "src/a.rs".into(),
                        sha: "sha-a".into(),
                        size: 1,
                        mtime: 1,
                    },
                    Seen {
                        path: "src/b.rs".into(),
                        sha: "sha-b".into(),
                        size: 1,
                        mtime: 1,
                    },
                ])
                .unwrap();
        }

        let expected_facts = serde_json::to_vec(&facts_a).unwrap();
        let expected_macros_a = serde_json::to_vec(&macros_a).unwrap();

        // Facts themselves exceed the budget (checked via `has_facts` first).
        let mut store = Store::open(&db, false).unwrap();
        store.set_preload_budget(1);
        assert!(store.has_facts("src/a.rs", "sha-a"));
        assert!(!store.has_facts("src/missing.rs", "sha-m"));
        let got_facts = store.facts("src/a.rs", "sha-a", "fp-a").unwrap();
        assert!(store.preload_overflowed);
        assert!(store.preloaded_facts.is_empty());
        assert!(store.preloaded_macros.is_empty());
        assert_eq!(serde_json::to_vec(&got_facts).unwrap(), expected_facts);
        assert_eq!(store.macros("src/a.rs", "sha-a"), Some(macros_a.clone()));
        assert_eq!(store.macros("src/b.rs", "sha-b"), Some(macros_b.clone()));
        assert!(store.facts("src/missing.rs", "sha-m", "fp-m").is_none());
        assert!(store.macros("src/missing.rs", "sha-m").is_none());

        // Facts fit within the budget, but facts + macros exceed it.
        let mut store2 = Store::open(&db, false).unwrap();
        store2.set_preload_budget(expected_facts.len() as u64 + expected_macros_a.len() as u64);
        assert!(store2.has_facts("src/a.rs", "sha-a"));
        let got_facts2 = store2.facts("src/a.rs", "sha-a", "fp-a").unwrap();
        assert!(store2.preload_overflowed);
        assert!(store2.preloaded_facts.is_empty());
        assert!(store2.preloaded_macros.is_empty());
        assert_eq!(serde_json::to_vec(&got_facts2).unwrap(), expected_facts);
        assert_eq!(store2.macros("src/a.rs", "sha-a"), Some(macros_a));
        assert_eq!(store2.macros("src/b.rs", "sha-b"), Some(macros_b));
    }

    #[test]
    fn facts_batch_query_uses_primary_key_index() {
        let dir = tempfile::tempdir().unwrap();
        let cache = GlobalCache::open_once(&dir.path().join("shared.facts-cache")).unwrap();
        let sql = format!("EXPLAIN QUERY PLAN {}", GlobalCache::FACTS_BATCH_QUERY);
        let mut stmt = cache.c.prepare(&sql).unwrap();
        let details: Vec<String> = stmt
            .query_map(params!["rust", "[\"abc\"]"], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let plan = details.join("\n");
        assert!(
            !plan.contains("SCAN facts"),
            "facts_batch must not scan `facts`, got plan:\n{plan}"
        );
        assert!(
            plan.contains("SEARCH facts") && plan.contains("sqlite_autoindex_facts_1"),
            "expected PRIMARY KEY index search on `facts`, got plan:\n{plan}"
        );
    }

    #[test]
    fn facts_batch_distinguishes_lang_and_fp_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let cache = GlobalCache::open_once(&dir.path().join("shared.facts-cache")).unwrap();
        let tx = cache.c.unchecked_transaction().unwrap();
        {
            let mut ins = tx
                .prepare(
                    "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES(?1, ?2, ?3, ?4, 0)",
                )
                .unwrap();
            ins.execute(params!["rust", "shared", "fp1", b"rs-1".as_slice()])
                .unwrap();
            ins.execute(params!["rust", "shared", "fp2", b"rs-2".as_slice()])
                .unwrap();
            ins.execute(params![
                "rust",
                "shared",
                "fp-extra",
                b"rs-extra".as_slice()
            ])
            .unwrap();
            ins.execute(params!["python", "shared", "fp1", b"py-1".as_slice()])
                .unwrap();
            ins.execute(params!["ts", "shared", "fp1", b"ts-1".as_slice()])
                .unwrap();
            // Add >500 distinct SHAs for one language to exercise chunking.
            for i in 0..505 {
                let sha = format!("sha-{i:04}");
                ins.execute(params!["rust", sha, "fp", i.to_string().into_bytes()])
                    .unwrap();
            }
        }
        tx.commit().unwrap();

        let owned_shas: Vec<String> = (0..505).map(|i| format!("sha-{i:04}")).collect();
        let mut keys: Vec<(&str, &str, &str)> = vec![
            ("rust", "shared", "fp1"),
            ("rust", "shared", "fp1"), // duplicate request
            ("rust", "shared", "fp2"),
            ("python", "shared", "fp1"),
            ("rust", "shared", "missing-fp"),
            ("go", "shared", "fp1"),
        ];
        for sha in &owned_shas {
            keys.push(("rust", sha.as_str(), "fp"));
        }

        let got = cache.facts_batch(&keys);
        assert_eq!(got.len(), 3 + owned_shas.len());
        assert_eq!(got.get(&("rust", "shared", "fp1")), Some(&b"rs-1".to_vec()));
        assert_eq!(got.get(&("rust", "shared", "fp2")), Some(&b"rs-2".to_vec()));
        assert_eq!(
            got.get(&("python", "shared", "fp1")),
            Some(&b"py-1".to_vec())
        );
        assert!(!got.contains_key(&("rust", "shared", "fp-extra")));
        assert!(!got.contains_key(&("ts", "shared", "fp1")));
        assert!(!got.contains_key(&("rust", "shared", "missing-fp")));
        assert!(!got.contains_key(&("go", "shared", "fp1")));
        for (i, sha) in owned_shas.iter().enumerate() {
            assert_eq!(
                got.get(&("rust", sha.as_str(), "fp")),
                Some(&i.to_string().into_bytes())
            );
        }
    }

    #[test]
    fn store_facts_prefetch_handles_multi_lang_and_fp_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let global_path = global_facts_path(&db).unwrap();
        let cache = GlobalCache::open_once(&global_path).unwrap();
        let rust_lang = ts::lang_cache_key("src/a.rs").unwrap();
        let py_lang = ts::lang_cache_key("src/a.py").unwrap();
        assert_ne!(rust_lang, py_lang);

        let tagged_facts = |tag: &str| {
            let mut value = serde_json::to_value(FileFacts::default()).unwrap();
            value["rust_links"] = serde_json::json!([[tag, tag]]);
            let parsed: FileFacts = serde_json::from_value(value).unwrap();
            serde_json::to_vec(&parsed).unwrap()
        };
        let rs_fp1 = tagged_facts("rs-fp1");
        let rs_fp2 = tagged_facts("rs-fp2");
        let py_fp1 = tagged_facts("py-fp1");

        cache
            .c
            .execute(
                "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES(?1, 'same', 'fp1', ?2, 0)",
                params![rust_lang, rs_fp1],
            )
            .unwrap();
        cache
            .c
            .execute(
                "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES(?1, 'same', 'fp2', ?2, 0)",
                params![rust_lang, rs_fp2],
            )
            .unwrap();
        cache
            .c
            .execute(
                "INSERT INTO facts(lang, sha, fp, body, last_used) VALUES(?1, 'same', 'fp1', ?2, 0)",
                params![py_lang, py_fp1],
            )
            .unwrap();
        drop(cache);

        let mut store = Store::open(&db, false).unwrap();
        let _guard = PrefetchFactsGuard::install(vec![
            ("src/a.rs".into(), "same".into(), "fp1".into()),
            ("src/b.rs".into(), "same".into(), "fp1".into()), // second use of same (lang, sha, fp)
            ("src/c.rs".into(), "same".into(), "fp2".into()),
            ("src/a.py".into(), "same".into(), "fp1".into()),
            ("src/missing.rs".into(), "same".into(), "fp-none".into()),
        ]);

        assert_eq!(
            serde_json::to_vec(&store.facts("src/a.rs", "same", "fp1").unwrap()).unwrap(),
            rs_fp1
        );
        assert_eq!(
            serde_json::to_vec(&store.facts("src/b.rs", "same", "fp1").unwrap()).unwrap(),
            rs_fp1
        );
        assert_eq!(
            serde_json::to_vec(&store.facts("src/c.rs", "same", "fp2").unwrap()).unwrap(),
            rs_fp2
        );
        assert_eq!(
            serde_json::to_vec(&store.facts("src/a.py", "same", "fp1").unwrap()).unwrap(),
            py_fp1
        );
        assert!(store.facts("src/missing.rs", "same", "fp-none").is_none());
        assert_eq!(store.global_hits, 4);
    }
}

thread_local! {
    /// Queued `(path, sha, fp)` keys for batched L2 `facts_batch` prefetch on the first L1 miss.
    static PREFETCH_FACTS_KEYS: std::cell::RefCell<Option<Vec<(String, String, String)>>> =
        const { std::cell::RefCell::new(None) };
    /// Queued `(path, sha)` keys for batched L2 `macros_batch` prefetch on the first L1 miss.
    static PREFETCH_MACROS_KEYS: std::cell::RefCell<Option<Vec<(String, String)>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) struct PrefetchFactsGuard;

impl PrefetchFactsGuard {
    pub(crate) fn install(keys: Vec<(String, String, String)>) -> Self {
        PREFETCH_FACTS_KEYS.with(|slot| *slot.borrow_mut() = Some(keys));
        Self
    }
}

impl Drop for PrefetchFactsGuard {
    fn drop(&mut self) {
        PREFETCH_FACTS_KEYS.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

pub(crate) struct PrefetchMacrosGuard;

impl PrefetchMacrosGuard {
    pub(crate) fn install(keys: Vec<(String, String)>) -> Self {
        PREFETCH_MACROS_KEYS.with(|slot| *slot.borrow_mut() = Some(keys));
        Self
    }
}

impl Drop for PrefetchMacrosGuard {
    fn drop(&mut self) {
        PREFETCH_MACROS_KEYS.with(|slot| {
            slot.borrow_mut().take();
        });
    }
}

type MacroEntry = Vec<(String, Option<bool>)>;
type FactEntry = ((String, String, String), FileFacts);
type RawFactRow = (String, String, String, Vec<u8>);

/// Maximum total raw blob bytes retained in memory when preloading L1 `facts`/`macros` tables.
/// Above this budget, `Store` skips in-memory preload and falls back to keyed SQLite point lookups.
const PRELOAD_BYTE_BUDGET: u64 = 256 * 1024 * 1024;

/// Per-file parser facts and compiler documents, in `<graph>.facts`. A cache: a missing or bad row means "read the file".
pub(crate) struct Store {
    pub(super) c: Connection,
    db: PathBuf,
    /// A full build ignores what is stored (it reads every file) but still writes it.
    fresh: bool,
    pending_facts: Vec<(String, String, String, Vec<u8>)>,
    pending_macros: Vec<(String, String, Vec<u8>)>,
    pub(super) global: Option<GlobalCache>,
    global_probed: bool,
    known_facts: std::cell::OnceCell<HashSet<(String, String)>>,
    raw_facts: std::cell::RefCell<Option<Vec<RawFactRow>>>,
    raw_facts_loaded: std::cell::Cell<bool>,
    preload_budget: u64,
    preload_overflowed: bool,
    preloaded_loaded: bool,
    preloaded_facts: HashMap<(String, String, String), FileFacts>,
    preloaded_macros: HashMap<(String, String), MacroEntry>,
    global_facts_prefetched: bool,
    global_macros_prefetched: bool,
    global_facts_batch_active: bool,
    global_macros_batch_active: bool,
    prefetched_global_facts: HashMap<(&'static str, String, String), (Vec<u8>, usize)>,
    prefetched_global_macros: HashMap<String, (Vec<u8>, usize)>,
    pending_global_facts: Vec<(&'static str, String, String, Vec<u8>)>,
    pending_global_macros: Vec<(String, Vec<u8>)>,
    touched_global_facts: Vec<(&'static str, String, String)>,
    touched_global_macros: Vec<String>,
    global_hits: usize,
}

impl Store {
    /// Open (or create) the facts store of `db`. It is a cache: one that cannot be opened or read as this build expects
    /// (corrupt, foreign, an older shape) is deleted and made again, so it never stops a build.
    pub fn open(db: &Path, fresh: bool) -> Result<Store> {
        Self::open_with(db, fresh, STORE_BUSY)
    }

    /// `open`, waiting at most `busy` for another connection that holds the store.
    pub fn open_with(db: &Path, fresh: bool, busy: Duration) -> Result<Store> {
        let path = facts_path(db);
        footnote_core::no_links(&path)?;
        match Self::open_once(db, fresh, busy) {
            Ok(s) => Ok(s),
            Err(e) if is_busy(&e) => Err(e),
            Err(_) => {
                remove_sqlite_files(&path);
                Self::open_once(db, fresh, busy)
            }
        }
    }

    fn open_once(db: &Path, fresh: bool, busy: Duration) -> Result<Store> {
        let path = facts_path(db);
        footnote_core::no_links(&path)?;
        let mut c = Connection::open(path)?;
        c.busy_timeout(busy)?;
        c.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        crate::query::tune(&c);
        let tx = c.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )?;
        let version = |key: &str| -> rusqlite::Result<Option<String>> {
            tx.query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
                .optional()
        };
        let facts_ok = version("version")?.as_deref() == Some(FACTS_VERSION);
        let compiler_ok = version("compiler_version")?.as_deref() == Some(COMPILER_VERSION);
        if !facts_ok {
            tx.execute_batch("DROP TABLE IF EXISTS facts; DROP TABLE IF EXISTS macros;")?;
        }
        if !compiler_ok {
            tx.execute_batch("DROP TABLE IF EXISTS compiler;")?;
        }
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS facts(path TEXT NOT NULL, sha TEXT NOT NULL, fp TEXT NOT NULL, body BLOB NOT NULL,
               PRIMARY KEY(path, sha, fp));
             CREATE TABLE IF NOT EXISTS macros(path TEXT NOT NULL, sha TEXT NOT NULL, body BLOB NOT NULL, PRIMARY KEY(path, sha));
             CREATE TABLE IF NOT EXISTS compiler(path TEXT NOT NULL, sha TEXT NOT NULL, body BLOB NOT NULL,
               PRIMARY KEY(path, sha));",
        )?;
        // Tables made by another shape fail here, and the store is made again.
        for probe in [
            "SELECT path, sha, fp, body FROM facts LIMIT 0",
            "SELECT path, sha, body FROM macros LIMIT 0",
            "SELECT path, sha, body FROM compiler LIMIT 0",
        ] {
            tx.prepare(probe)?;
        }
        if !facts_ok {
            tx.execute(
                "INSERT OR REPLACE INTO meta VALUES('version', ?1)",
                [FACTS_VERSION],
            )?;
        }
        if !compiler_ok {
            tx.execute(
                "INSERT OR REPLACE INTO meta VALUES('compiler_version', ?1)",
                [COMPILER_VERSION],
            )?;
        }
        tx.commit()?;
        Ok(Store {
            c,
            db: db.to_path_buf(),
            fresh,
            pending_facts: Vec::new(),
            pending_macros: Vec::new(),
            global: None,
            global_probed: false,
            known_facts: std::cell::OnceCell::new(),
            raw_facts: std::cell::RefCell::new(None),
            raw_facts_loaded: std::cell::Cell::new(false),
            preload_budget: PRELOAD_BYTE_BUDGET,
            preload_overflowed: false,
            preloaded_loaded: false,
            preloaded_facts: HashMap::new(),
            preloaded_macros: HashMap::new(),
            global_facts_prefetched: false,
            global_macros_prefetched: false,
            global_facts_batch_active: false,
            global_macros_batch_active: false,
            prefetched_global_facts: HashMap::new(),
            prefetched_global_macros: HashMap::new(),
            pending_global_facts: Vec::new(),
            pending_global_macros: Vec::new(),
            touched_global_facts: Vec::new(),
            touched_global_macros: Vec::new(),
            global_hits: 0,
        })
    }

    fn global_cache(&mut self) -> Option<&mut GlobalCache> {
        if !self.global_probed {
            self.global_probed = true;
            self.global = GlobalCache::open(&self.db);
        }
        self.global.as_mut()
    }

    #[cfg(test)]
    pub(super) fn set_preload_budget(&mut self, budget: u64) {
        self.preload_budget = budget;
    }

    /// Read raw `facts` rows up to `budget` bytes so `has_facts` and `ensure_preloaded` share a single table scan
    /// without retaining unbounded raw JSON blobs in memory.
    fn load_raw_facts_bounded(&self, budget: u64) -> (Vec<RawFactRow>, u64, bool) {
        self.raw_facts_loaded.set(true);
        let mut fact_rows: Vec<RawFactRow> = Vec::new();
        let mut total_bytes: u64 = 0;
        let mut overflowed = false;
        count_queried(1);
        if let Ok(mut q) = self.c.prepare("SELECT path, sha, fp, body FROM facts")
            && let Ok(rows) = q.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Vec<u8>>(3)?,
                ))
            })
        {
            for row in rows.flatten() {
                total_bytes = total_bytes.saturating_add(row.3.len() as u64);
                if total_bytes > budget {
                    overflowed = true;
                    fact_rows.clear();
                    break;
                }
                fact_rows.push(row);
            }
        }
        (fact_rows, total_bytes, overflowed)
    }

    fn ensure_preloaded(&mut self) {
        if self.fresh || self.preloaded_loaded {
            return;
        }
        self.preloaded_loaded = true;
        let budget = self.preload_budget;
        let raw_already_counted = self.raw_facts_loaded.get();
        let (mut fact_rows, raw_bytes, mut overflowed) = if raw_already_counted {
            match self.raw_facts.borrow_mut().take() {
                Some(rows) => {
                    let bytes: u64 = rows
                        .iter()
                        .fold(0u64, |acc, r| acc.saturating_add(r.3.len() as u64));
                    if bytes > budget {
                        drop(rows);
                        (Vec::new(), bytes, true)
                    } else {
                        (rows, bytes, false)
                    }
                }
                None => (Vec::new(), 0, true),
            }
        } else {
            self.load_raw_facts_bounded(budget)
        };
        if overflowed {
            self.preload_overflowed = true;
            drop(fact_rows);
            if !raw_already_counted {
                count_bytes_read(raw_bytes);
            }
            return;
        }
        let mut macro_bytes: u64 = 0;
        let mut budget_used = raw_bytes;
        count_queried(1);
        if let Ok(mut q) = self.c.prepare("SELECT path, sha, body FROM macros")
            && let Ok(rows) = q.query_map([], |r| {
                let b = r.get_ref(2)?.as_blob()?;
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    b.len() as u64,
                    serde_json::from_slice::<MacroEntry>(b).ok(),
                ))
            })
        {
            for (p, s, len, m) in rows.flatten() {
                macro_bytes = macro_bytes.saturating_add(len);
                budget_used = budget_used.saturating_add(len);
                if budget_used > budget {
                    overflowed = true;
                    break;
                }
                if let Some(m) = m {
                    self.preloaded_macros.insert((p, s), m);
                }
            }
        }
        let newly_read = if raw_already_counted {
            macro_bytes
        } else {
            raw_bytes.saturating_add(macro_bytes)
        };
        count_bytes_read(newly_read);
        if overflowed {
            self.preload_overflowed = true;
            self.preloaded_macros.clear();
            drop(fact_rows);
            return;
        }
        if fact_rows.is_empty() {
            return;
        }
        count_deserialized(fact_rows.len());
        let workers = std::thread::available_parallelism().map_or(1, |n| n.get().clamp(1, 8));
        if fact_rows.len() >= 64 && workers > 1 {
            let total = fact_rows.len();
            let chunk = total.div_ceil(workers);
            let parts: Vec<Vec<FactEntry>> = std::thread::scope(|s| {
                let handles: Vec<_> = fact_rows
                    .chunks_mut(chunk)
                    .map(|part| {
                        s.spawn(move || {
                            part.iter_mut()
                                .filter_map(|(p, sha, fp, b)| {
                                    let bytes = std::mem::take(b);
                                    let decoded = serde_json::from_slice::<FileFacts>(&bytes).ok();
                                    drop(bytes);
                                    decoded.map(|f| {
                                        (
                                            (
                                                std::mem::take(p),
                                                std::mem::take(sha),
                                                std::mem::take(fp),
                                            ),
                                            f,
                                        )
                                    })
                                })
                                .collect::<Vec<_>>()
                        })
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|h| h.join().unwrap_or_default())
                    .collect()
            });
            drop(fact_rows);
            self.preloaded_facts.reserve(total);
            for part in parts {
                self.preloaded_facts.extend(part);
            }
        } else {
            self.preloaded_facts.reserve(fact_rows.len());
            for (p, sha, fp, b) in fact_rows {
                let decoded = serde_json::from_slice::<FileFacts>(&b).ok();
                drop(b);
                if let Some(f) = decoded {
                    self.preloaded_facts.insert((p, sha, fp), f);
                }
            }
        }
    }

    /// Parser `FileFacts` / macro entries satisfied from the cross-worktree L2 cache (`shared.facts-cache`).
    pub fn global_hits(&self) -> usize {
        self.global_hits
    }

    /// Whether the store of `db` holds parser facts of this release, read without changing it.
    pub fn facts_current(db: &Path) -> bool {
        let read = || -> rusqlite::Result<bool> {
            let c = Connection::open_with_flags(facts_path(db), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
            c.busy_timeout(INLINE_BUSY)?;
            let v: Option<String> = c
                .query_row("SELECT value FROM meta WHERE key = 'version'", [], |r| {
                    r.get(0)
                })
                .optional()?;
            Ok(v.as_deref() == Some(FACTS_VERSION))
        };
        read().unwrap_or(false)
    }

    /// Whether parser facts of `path` with content `sha` are stored (under any macro set).
    pub fn has_facts(&self, path: &str, sha: &str) -> bool {
        if self.fresh {
            return false;
        }
        let set = self.known_facts.get_or_init(|| {
            if !self.raw_facts_loaded.get() && !self.preloaded_loaded {
                let (rows, bytes, overflowed) = self.load_raw_facts_bounded(self.preload_budget);
                count_bytes_read(bytes);
                if !overflowed {
                    let out: HashSet<(String, String)> = rows
                        .iter()
                        .map(|(p, s, _, _)| (p.clone(), s.clone()))
                        .collect();
                    *self.raw_facts.borrow_mut() = Some(rows);
                    return out;
                }
            }
            count_queried(1);
            let mut out = HashSet::new();
            if let Ok(mut q) = self.c.prepare("SELECT path, sha FROM facts")
                && let Ok(rows) =
                    q.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (p, s) in rows.flatten() {
                    out.insert((p, s));
                }
            }
            out
        });
        set.contains(&(path.to_string(), sha.to_string()))
    }

    fn blob<T>(&self, sql: &str, p: &[&str], f: impl FnOnce(&[u8]) -> T) -> Option<T> {
        read_blob(&self.c, sql, p, f)
    }

    /// The parser facts of `path` with content `sha`, under any macro set: its definitions before a change.
    pub fn any_facts(&self, path: &str, sha: &str) -> Option<FileFacts> {
        self.blob(
            "SELECT body FROM facts WHERE path = ?1 AND sha = ?2 LIMIT 1",
            &[path, sha],
            |b| serde_json::from_slice(b).ok(),
        )?
    }

    /// A compiler document stored by the last precise build for `path` with content `sha`.
    pub fn compiler(&self, path: &str, sha: &str) -> Option<scip::Document> {
        self.blob(
            "SELECT body FROM compiler WHERE path = ?1 AND sha = ?2",
            &[path, sha],
            |b| serde_json::from_slice(b).ok(),
        )?
    }

    /// Replace every stored compiler document with `docs` (path, content hash, document).
    pub fn put_compiler(&mut self, docs: &[(String, String, &scip::Document)]) -> Result<()> {
        let tx = self.c.transaction()?;
        tx.execute("DELETE FROM compiler", [])?;
        {
            let mut add = tx.prepare("INSERT OR REPLACE INTO compiler VALUES(?1, ?2, ?3)")?;
            for (path, sha, d) in docs {
                add.execute(params![path, sha, serde_json::to_vec(d)?])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The compiler document the last precise build stored for `path`, whatever the file holds now, and its content hash.
    pub fn compiler_base(&self, path: &str) -> Option<(String, scip::Document)> {
        let (sha, doc) = self
            .c
            .query_row(
                "SELECT sha, body FROM compiler WHERE path = ?1 LIMIT 1",
                [path],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        serde_json::from_slice(r.get_ref(1)?.as_blob()?).ok(),
                    ))
                },
            )
            .optional()
            .ok()
            .flatten()?;
        Some((sha, doc?))
    }

    /// Keep only the compiler documents of `keep` (path, content hash), and those of `paths` whatever their hash: files
    /// re-parsed since the precise build, whose later syncs still carry over what the compiler defined in them.
    pub fn retain_compiler(
        &mut self,
        keep: &HashSet<(String, String)>,
        paths: &HashSet<String>,
    ) -> Result<()> {
        let rows: Vec<(String, String)> = {
            let mut q = self.c.prepare("SELECT path, sha FROM compiler")?;
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?
        };
        let tx = self.c.transaction()?;
        {
            let mut del = tx.prepare("DELETE FROM compiler WHERE path = ?1 AND sha = ?2")?;
            for (p, s) in rows {
                if !paths.contains(&p) && !keep.contains(&(p.clone(), s.clone())) {
                    del.execute(params![p, s])?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Write what the build extracted, and drop facts of files and versions the build did not see.
    pub fn commit(&mut self, seen: &[Seen]) -> Result<()> {
        let current: HashMap<&str, &str> = seen
            .iter()
            .map(|s| (s.path.as_str(), s.sha.as_str()))
            .collect();
        let tx = self.c.transaction()?;
        {
            let mut add = tx.prepare("INSERT OR REPLACE INTO facts VALUES(?1, ?2, ?3, ?4)")?;
            for (p, s, fp, b) in self.pending_facts.drain(..) {
                add.execute(params![p, s, fp, b])?;
            }
            let mut add = tx.prepare("INSERT OR REPLACE INTO macros VALUES(?1, ?2, ?3)")?;
            for (p, s, b) in self.pending_macros.drain(..) {
                add.execute(params![p, s, b])?;
            }
        }
        let has_any_compiler: bool =
            tx.query_row("SELECT EXISTS(SELECT 1 FROM compiler LIMIT 1)", [], |r| {
                r.get(0)
            })?;
        for (table, sql) in [
            ("facts", "SELECT DISTINCT path, sha FROM facts"),
            ("macros", "SELECT path, sha FROM macros"),
        ] {
            let rows: Vec<(String, String)> = {
                let mut q = tx.prepare(sql)?;
                q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                    .collect::<rusqlite::Result<_>>()?
            };
            let mut has_compiler = if has_any_compiler {
                Some(tx.prepare("SELECT 1 FROM compiler WHERE path = ?1 AND sha = ?2")?)
            } else {
                None
            };
            let mut del =
                tx.prepare(&format!("DELETE FROM {table} WHERE path = ?1 AND sha = ?2"))?;
            for (p, s) in rows {
                if current.get(p.as_str()) != Some(&s.as_str()) {
                    // The version a stored compiler document was built from stays: a later sync compares with it.
                    let base: bool = match has_compiler.as_mut() {
                        Some(stmt) => stmt
                            .query_row(params![&p, &s], |_| Ok(()))
                            .optional()?
                            .is_some(),
                        None => false,
                    };
                    if !base {
                        del.execute(params![p, s])?;
                    }
                }
            }
        }
        tx.commit()?;
        let facts = std::mem::take(&mut self.pending_global_facts);
        let macros = std::mem::take(&mut self.pending_global_macros);
        let touched_facts = std::mem::take(&mut self.touched_global_facts);
        let touched_macros = std::mem::take(&mut self.touched_global_macros);
        if (!facts.is_empty()
            || !macros.is_empty()
            || !touched_facts.is_empty()
            || !touched_macros.is_empty())
            && let Some(g) = self.global_cache()
        {
            // L2 is purely an opportunistic cache; lock contention or quota errors never fail the build.
            let _ = g.commit(facts, macros, touched_facts, touched_macros);
        }
        Ok(())
    }
}

impl FactsCache for Store {
    fn facts(&mut self, path: &str, sha: &str, fp: &str) -> Option<FileFacts> {
        if !self.fresh {
            self.ensure_preloaded();
            if self.preload_overflowed {
                if let Some(Ok(f)) = self.blob(
                    "SELECT body FROM facts WHERE path = ?1 AND sha = ?2 AND fp = ?3",
                    &[path, sha, fp],
                    |b| serde_json::from_slice::<FileFacts>(b),
                ) {
                    count_deserialized(1);
                    return Some(f);
                }
            } else if let Some(f) =
                self.preloaded_facts
                    .remove(&(path.to_string(), sha.to_string(), fp.to_string()))
            {
                return Some(f);
            }
        }
        let lang = ts::lang_cache_key(path)?;
        if !self.global_facts_prefetched {
            self.global_facts_prefetched = true;
            if let Some(queued) = PREFETCH_FACTS_KEYS.with(|s| s.borrow_mut().take()) {
                self.global_facts_batch_active = true;
                let mut miss_keys: Vec<(&'static str, String, String)> = Vec::new();
                let mut counts: HashMap<(&'static str, String, String), usize> = HashMap::new();
                for k in queued {
                    if !self.fresh && self.preloaded_facts.contains_key(&k) {
                        continue;
                    }
                    let Some(l) = ts::lang_cache_key(&k.0) else {
                        continue;
                    };
                    let key = (l, k.1, k.2);
                    let entry = counts.entry(key.clone()).or_insert(0);
                    if *entry == 0 {
                        miss_keys.push(key);
                    }
                    *entry += 1;
                }
                if !miss_keys.is_empty()
                    && let Some(g) = self.global_cache()
                {
                    let refs: Vec<(&str, &str, &str)> = miss_keys
                        .iter()
                        .map(|(l, s, f)| (*l, s.as_str(), f.as_str()))
                        .collect();
                    let langs: HashMap<&str, &'static str> =
                        miss_keys.iter().map(|(l, _, _)| (*l, *l)).collect();
                    let fetched = g.facts_batch(&refs);
                    self.prefetched_global_facts = fetched
                        .into_iter()
                        .filter_map(|((l, s, f), b)| {
                            let static_l = langs.get(l).copied()?;
                            let k = (static_l, s.to_string(), f.to_string());
                            let uses = counts.get(&k).copied().unwrap_or(1);
                            Some((k, (b, uses)))
                        })
                        .collect();
                }
            }
        }
        let key = (lang, sha.to_string(), fp.to_string());
        let b = if let Some((buf, rem)) = self.prefetched_global_facts.get_mut(&key) {
            if *rem <= 1 {
                self.prefetched_global_facts.remove(&key).map(|(b, _)| b)?
            } else {
                *rem -= 1;
                buf.clone()
            }
        } else if self.global_facts_batch_active {
            return None;
        } else {
            self.global_cache()?.facts(lang, sha, fp)?
        };
        count_deserialized(1);
        let parsed: FileFacts = serde_json::from_slice(&b).ok()?;
        // Promote into L1 on commit without rewriting the L2 blob.
        self.pending_facts
            .push((path.into(), sha.into(), fp.into(), b));
        self.touched_global_facts
            .push((lang, sha.into(), fp.into()));
        self.global_hits += 1;
        Some(parsed)
    }
    fn put_facts(&mut self, path: &str, sha: &str, fp: &str, facts: &FileFacts) {
        count_parsed(1);
        if let Ok(b) = serde_json::to_vec(facts) {
            if global_facts_path(&self.db).is_some()
                && let Some(lang) = ts::lang_cache_key(path)
            {
                self.pending_global_facts
                    .push((lang, sha.into(), fp.into(), b.clone()));
            }
            self.pending_facts
                .push((path.into(), sha.into(), fp.into(), b));
        }
    }
    fn macros(&mut self, path: &str, sha: &str) -> Option<Vec<(String, Option<bool>)>> {
        if !self.fresh {
            self.ensure_preloaded();
            if self.preload_overflowed {
                if let Some(Ok(m)) = self.blob(
                    "SELECT body FROM macros WHERE path = ?1 AND sha = ?2",
                    &[path, sha],
                    |b| serde_json::from_slice::<MacroEntry>(b),
                ) {
                    return Some(m);
                }
            } else if let Some(m) = self
                .preloaded_macros
                .remove(&(path.to_string(), sha.to_string()))
            {
                return Some(m);
            }
        }
        let _ = ts::lang_cache_key(path)?;
        if !self.global_macros_prefetched {
            self.global_macros_prefetched = true;
            if let Some(queued) = PREFETCH_MACROS_KEYS.with(|s| s.borrow_mut().take()) {
                self.global_macros_batch_active = true;
                let mut miss_shas: Vec<String> = Vec::new();
                let mut counts: HashMap<String, usize> = HashMap::new();
                for k in queued {
                    if !self.fresh && self.preloaded_macros.contains_key(&k) {
                        continue;
                    }
                    if ts::lang_cache_key(&k.0).is_none() {
                        continue;
                    }
                    let entry = counts.entry(k.1.clone()).or_insert(0);
                    if *entry == 0 {
                        miss_shas.push(k.1);
                    }
                    *entry += 1;
                }
                if !miss_shas.is_empty()
                    && let Some(g) = self.global_cache()
                {
                    let refs: Vec<&str> = miss_shas.iter().map(String::as_str).collect();
                    let fetched = g.macros_batch(&refs);
                    self.prefetched_global_macros = fetched
                        .into_iter()
                        .map(|(s, b)| {
                            let uses = counts.get(s).copied().unwrap_or(1);
                            (s.to_string(), (b, uses))
                        })
                        .collect();
                }
            }
        }
        let b = if let Some((buf, rem)) = self.prefetched_global_macros.get_mut(sha) {
            if *rem <= 1 {
                self.prefetched_global_macros.remove(sha).map(|(b, _)| b)?
            } else {
                *rem -= 1;
                buf.clone()
            }
        } else if self.global_macros_batch_active {
            return None;
        } else {
            self.global_cache()?.macros(sha)?
        };
        let parsed: Vec<(String, Option<bool>)> = serde_json::from_slice(&b).ok()?;
        self.pending_macros.push((path.into(), sha.into(), b));
        self.touched_global_macros.push(sha.into());
        self.global_hits += 1;
        Some(parsed)
    }
    fn put_macros(&mut self, path: &str, sha: &str, macros: &[(String, Option<bool>)]) {
        if let Ok(b) = serde_json::to_vec(macros) {
            if global_facts_path(&self.db).is_some() && ts::lang_cache_key(path).is_some() {
                self.pending_global_macros.push((sha.into(), b.clone()));
            }
            self.pending_macros.push((path.into(), sha.into(), b));
        }
    }
}
