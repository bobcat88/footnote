//! The one database schema (corpus and agent memory share it), its migrations, chunk storage and keyword search.
use anyhow::{Result, bail};
use footnote_core::Sha256;
use footnote_core::no_links;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::{Value, json};
use std::{fs, path::Path, time::Duration};

pub const SCHEMA: i64 = 6;
/// Oldest schema version readable without migration.
/// Schema v6 changes only the internal storage of `search_fts`/`records_fts` (external-content FTS5 + triggers)
/// and adds `chunks.title` for the FTS view; all read-only queries work identically on v5, while writable opens
/// still migrate v5 -> v6 atomically.
pub const MIN_READ_SCHEMA: i64 = 5;
/// Canonical non-duplicated heading SQL expression shared by `search_fts_content`, FTS5 triggers,
/// and [`canonical_heading`] (#819).
macro_rules! fts_heading_sql {
    ($title:literal, $heading:literal) => {
        concat!(
            "CASE WHEN ",
            $title,
            " = '' THEN ",
            $heading,
            " WHEN ",
            $heading,
            " = '' THEN ",
            $title,
            " WHEN ",
            $heading,
            " = ",
            $title,
            " OR substr(",
            $heading,
            ", 1, length(",
            $title,
            ") + 1) = ",
            $title,
            " || ' ' THEN ",
            $heading,
            " ELSE ",
            $title,
            " || ' ' || ",
            $heading,
            " END"
        )
    };
}
const CANONICAL_FTS_VIEW_MARKER: &str = "substr(c.heading, 1, length(c.title) + 1)";
macro_rules! search_fts_view_sql {
    () => {
        concat!(
            "CREATE VIEW IF NOT EXISTS search_fts_content AS\n",
            "SELECT c.id, c.text,\n",
            "       ",
            fts_heading_sql!("c.title", "c.heading"),
            " AS heading\n",
            "FROM chunks c\n",
            "JOIN sources s ON s.id = c.source_id\n",
            "WHERE s.status = 'indexed';\n"
        )
    };
}
macro_rules! search_fts_triggers_sql {
    () => {
        concat!(
            "CREATE TRIGGER IF NOT EXISTS chunks_ai AFTER INSERT ON chunks\n",
            "WHEN (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'\n",
            "BEGIN\n",
            "    INSERT INTO search_fts(rowid,text,heading)\n",
            "    VALUES(new.id,new.text,",
            fts_heading_sql!("new.title", "new.heading"),
            ");\n",
            "END;\n",
            "CREATE TRIGGER IF NOT EXISTS chunks_ad AFTER DELETE ON chunks\n",
            "WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'\n",
            "BEGIN\n",
            "    INSERT INTO search_fts(search_fts,rowid,text,heading)\n",
            "    VALUES('delete',old.id,old.text,",
            fts_heading_sql!("old.title", "old.heading"),
            ");\n",
            "END;\n",
            "CREATE TRIGGER IF NOT EXISTS chunks_au AFTER UPDATE OF text,heading,title,source_id ON chunks\n",
            "WHEN (SELECT status FROM sources WHERE id = old.source_id) = 'indexed'\n",
            "  OR (SELECT status FROM sources WHERE id = new.source_id) = 'indexed'\n",
            "BEGIN\n",
            "    INSERT INTO search_fts(search_fts,rowid,text,heading)\n",
            "    SELECT 'delete',old.id,old.text,",
            fts_heading_sql!("old.title", "old.heading"),
            "\n",
            "    WHERE (SELECT status FROM sources WHERE id = old.source_id) = 'indexed';\n",
            "    INSERT INTO search_fts(rowid,text,heading)\n",
            "    SELECT new.id,new.text,",
            fts_heading_sql!("new.title", "new.heading"),
            "\n",
            "    WHERE (SELECT status FROM sources WHERE id = new.source_id) = 'indexed';\n",
            "END;\n",
            "CREATE TRIGGER IF NOT EXISTS sources_status_au AFTER UPDATE OF status ON sources\n",
            "WHEN old.status <> new.status\n",
            "BEGIN\n",
            "    INSERT INTO search_fts(search_fts,rowid,text,heading)\n",
            "    SELECT 'delete',id,text,",
            fts_heading_sql!("title", "heading"),
            "\n",
            "    FROM chunks WHERE source_id = old.id AND old.status = 'indexed';\n",
            "    INSERT INTO search_fts(rowid,text,heading)\n",
            "    SELECT id,text,",
            fts_heading_sql!("title", "heading"),
            "\n",
            "    FROM chunks WHERE source_id = new.id AND new.status = 'indexed';\n",
            "END;"
        )
    };
}
const SEARCH_FTS_SQL: &str = concat!(
    search_fts_view_sql!(),
    "CREATE VIRTUAL TABLE search_fts USING fts5(text,heading,content='search_fts_content',content_rowid='id',tokenize='unicode61 remove_diacritics 2');\n",
    search_fts_triggers_sql!()
);
const SEARCH_FTS_VIEW_AND_TRIGGERS_SQL: &str =
    concat!(search_fts_view_sql!(), search_fts_triggers_sql!());
pub const MEMORY_MIGRATION: &str = "CREATE TABLE memories(source_id INTEGER PRIMARY KEY REFERENCES sources(id),kind TEXT NOT NULL CHECK(kind IN ('preference','fact','fix','session')),scope TEXT NOT NULL,observed_at TEXT NOT NULL,session TEXT,supersedes INTEGER REFERENCES sources(id));";
/// Source paths of agent memories start with this marker (no file behind them).
pub const MEMORY_PREFIX: &str = "memory:";

// SQLite's trim defaults to spaces. Include Rust's whitespace set for legacy scope spellings.
// One definition serves the queries (`m.scope`) and the expression index (`scope`): SQLite matches an
// expression index only when the query expression is the indexed one, column alias aside.
macro_rules! normalized_scope_sql {
    ($column:literal) => {
        concat!(
            "lower(trim(",
            $column,
            ",char(9,10,11,12,13,32,133,160,5760,8192,8193,8194,8195,8196,8197,8198,8199,8200,8201,8202,8232,8233,8239,8287,12288)))"
        )
    };
}
macro_rules! memory_scope_sql {
    () => {
        normalized_scope_sql!("m.scope")
    };
}
pub const MEMORY_SCOPE: &str = memory_scope_sql!();
/// Index on the normalized scope, so `MEMORY_SCOPE` filters (`=`, `IN`, with or without `kind`) search instead of scan
/// (#475). Created on writable opens; read-only opens of older files work without it and scan as before.
pub const MEMORY_SCOPE_NORM_INDEX: &str = concat!(
    "CREATE INDEX IF NOT EXISTS memory_scope_norm ON memories(",
    normalized_scope_sql!("scope"),
    ",kind)"
);
macro_rules! pack_order_kinds_sql {
    ($column:literal) => {
        concat!($column, " IN ('preference','session')")
    };
}
/// The condition a query repeats beside `m.kind='...'` to read `memory_scope_norm_kind_obs`: SQLite uses a partial index
/// only when the query states its condition. Without it, a query keeps the plan it had before that index.
pub const PACK_ORDER_KINDS: &str = pack_order_kinds_sql!("m.kind");
/// Startup-pack order for one scope and kind, newest first (#975). Partial on the kinds the pack reads one at a time:
/// a list of kinds (facts and fixes) needs a sort anyway, so those rows pay no extra write.
const MEMORY_SCOPE_NORM_KIND_OBS_INDEX: &str = concat!(
    "CREATE INDEX IF NOT EXISTS memory_scope_norm_kind_obs ON memories(",
    normalized_scope_sql!("scope"),
    ",kind,observed_at DESC,source_id DESC) WHERE ",
    pack_order_kinds_sql!("kind")
);
/// Lets the expiry check read session memories only (#975).
const MEMORY_SESSIONS_BY_OBS_INDEX: &str = "CREATE INDEX IF NOT EXISTS memory_sessions_by_obs ON memories(source_id,observed_at) WHERE kind='session'";
pub const PUBLIC_MEMORY: &str = concat!(memory_scope_sql!(), "<>'personal'");

mod chunks;
#[cfg(feature = "encryption")]
mod encryption;
mod platform;
mod search;

use self::chunks::fetch_candidate_paths_by_ids;
pub(crate) use self::chunks::{
    FIRST_COPY_DEDUP, canonical_heading, fetch_hits_by_ids, public_chunk_filter,
};
pub use self::chunks::{
    HIT, TRUST, add_chunk, is_memory_db, personal_chunk_ids, public_chunk, public_chunk_sql,
    text_chunks,
};
#[cfg(test)]
use self::chunks::{
    PERSONAL_CHUNK_IDS_SQL, fetch_candidate_paths_by_ids_sql, fetch_hits_by_ids_sql, heading_of,
};
pub use self::chunks::{PlannedChunk, insert_chunks, plan_chunks};
#[cfg(test)]
pub(crate) use self::chunks::{personal_chunk_ids_calls, reset_personal_chunk_ids_calls};
#[cfg(all(test, feature = "encryption"))]
use self::encryption::sqlcipher_raw_key;
#[cfg(feature = "encryption")]
pub use self::encryption::{copy_encrypted, open_encrypted, open_encrypted_existing};
#[cfg(test)]
use self::platform::GIB_BYTES;
pub use self::platform::{
    APPLE_UMA_16G_MMAP_BYTES, APPLE_UMA_32G_MMAP_BYTES, DEFAULT_MMAP_BYTES, clone_or_copy_file,
    preferred_mmap_size, preferred_mmap_size_for, preferred_page_size, preferred_page_size_for,
};
#[allow(unused_imports)]
pub(crate) use self::search::cached_hit;
#[cfg(test)]
use self::search::{FRESHNESS_READS, freshness, fts5_chunks, json_len, plain_path};
pub(crate) use self::search::{
    FreshnessCache, HitFields, Urls, cached_hit_fields, check_query_limit, clear_freshness_memo,
    filtered_lexical_chunks, source_url,
};
pub use self::search::{
    PerSource, hit, lean, lexical_chunks, match_expr, search, search_with_cap, take_lean_bytes,
};

/// Return whether `name` exists as a table in `sqlite_master`.
pub fn table_exists(c: &Connection, name: &str) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
    )?
    .query_row([name], |r| r.get(0))?)
}

pub fn open(path: &Path, write: bool) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(
        path,
        if write {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY
        },
    )?;
    finish_open(c, write)
}

/// Open an existing unencrypted store with a short lock timeout and zero mmap for fast read-only probes (#586).
pub fn open_probe(path: &Path, timeout: Duration) -> Result<Connection> {
    no_links(path)?;
    let c = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    c.busy_timeout(timeout)?;
    c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA mmap_size=0;")?;
    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if !(MIN_READ_SCHEMA..=SCHEMA).contains(&version) {
        bail!("unsupported or unmigrated schema");
    }
    Ok(c)
}

/// Whether `c` is a SQLCipher connection (fail closed: an unreadable cipher status counts as encrypted).
/// Memory's in-RAM hot index refuses these connections (#983).
pub fn is_encrypted_conn(c: &Connection) -> bool {
    #[cfg(feature = "encryption")]
    {
        c.pragma_query_value(None, "cipher_status", |r| r.get::<_, String>(0))
            .map(|s| s != "0")
            .unwrap_or(true)
    }
    #[cfg(not(feature = "encryption"))]
    {
        let _ = c;
        false
    }
}

/// Run `f` in a `BEGIN IMMEDIATE` transaction on `c`: commit when it succeeds, roll back when it or the commit fails.
pub(crate) fn write_tx<T>(c: &Connection, f: impl FnOnce(&Connection) -> Result<T>) -> Result<T> {
    c.execute_batch("BEGIN IMMEDIATE")?;
    let r = f(c);
    if r.is_ok() {
        if let Err(e) = c.execute_batch("COMMIT") {
            if !c.is_autocommit() {
                let _ = c.execute_batch("ROLLBACK");
            }
            return Err(e.into());
        }
    } else if !c.is_autocommit() {
        let _ = c.execute_batch("ROLLBACK");
    }
    r
}

/// Lock wait for normal work on an open store.
const BUSY: Duration = Duration::from_secs(5);
/// Lock wait while `finish_open` sets up an unencrypted store (#580). The first open of a store switches it to WAL in a
/// rollback-journal transaction, and the last close checkpoints it; both hold an exclusive file lock across fsyncs.
/// Openers that lost the WAL race wait on that lock, and when the disk is busy the fsyncs outlast `BUSY`.
const OPEN_BUSY: Duration = Duration::from_secs(30);

const SOURCE_STATUS_INDEX: &str = "CREATE INDEX IF NOT EXISTS source_status ON sources(status)";
/// Lets `FIRST_COPY_DEDUP` find the chunks at one position of a source without reading the others.
const CHUNK_SOURCE_LINE_INDEX: &str =
    "CREATE INDEX IF NOT EXISTS chunk_source_line ON chunks(source_id,line,page,heading)";

/// Upgrade pre-#819 v6 `search_fts_content` view and triggers in place without bumping `SCHEMA` (keeps v5 read compatibility).
fn upgrade_search_fts_canonical_heading(c: &Connection) -> Result<()> {
    write_tx(c, |tx| {
        let view_sql: Option<String> = tx
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='view' AND name='search_fts_content'",
                [],
                |r| r.get(0),
            )
            .optional()?;
        if view_sql.is_none_or(|sql| sql.contains(CANONICAL_FTS_VIEW_MARKER)) {
            return Ok(());
        }
        tx.execute_batch(
            "DROP TRIGGER IF EXISTS chunks_ai;
             DROP TRIGGER IF EXISTS chunks_ad;
             DROP TRIGGER IF EXISTS chunks_au;
             DROP TRIGGER IF EXISTS sources_status_au;
             DROP VIEW IF EXISTS search_fts_content;",
        )?;
        tx.execute_batch(SEARCH_FTS_VIEW_AND_TRIGGERS_SQL)?;
        tx.execute_batch("INSERT INTO search_fts(search_fts) VALUES('rebuild');")?;
        Ok(())
    })
}

/// Build the `memories` indexes, `source_status`, `chunk_source_line` and the `records` filter indexes once on files that predate them, drop the raw `memory_scope` index no query uses (#965), and upgrade pre-#819 v6 FTS5 heading views/triggers in place. The lookup keeps later opens from taking a write lock.
fn ensure_memory_scope_index(c: &Connection) -> Result<()> {
    let (mut scope_present, mut status_present, mut session_present) = (false, false, false);
    let mut raw_scope_present = false;
    let (mut pack_order_present, mut sessions_by_obs_present) = (false, false);
    let (mut chunk_line_present, mut record_status_present, mut record_tech_present) =
        (false, false, false);
    let mut search_fts_needs_canonical_heading = false;
    {
        let mut stmt = c.prepare_cached(
            "SELECT type, name, COALESCE(sql, '') FROM sqlite_master \
             WHERE (type='index' AND name IN ('memory_scope','memory_scope_norm','memory_scope_norm_kind_obs','memory_sessions_by_obs','source_status','memory_session','chunk_source_line','records_status','records_tech_proj')) \
                OR (type='view' AND name='search_fts_content')",
        )?;
        for row in stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        })? {
            let (kind, name, sql) = row?;
            match (kind.as_str(), name.as_str()) {
                ("index", "memory_scope") => raw_scope_present = true,
                ("index", "memory_scope_norm") => scope_present = true,
                ("index", "memory_scope_norm_kind_obs") => pack_order_present = true,
                ("index", "memory_sessions_by_obs") => sessions_by_obs_present = true,
                ("index", "source_status") => status_present = true,
                ("index", "memory_session") => session_present = true,
                ("index", "chunk_source_line") => chunk_line_present = true,
                ("index", "records_status") => record_status_present = true,
                ("index", "records_tech_proj") => record_tech_present = true,
                ("view", "search_fts_content") if !sql.contains(CANONICAL_FTS_VIEW_MARKER) => {
                    search_fts_needs_canonical_heading = true;
                }
                _ => {}
            }
        }
    }
    if !scope_present {
        c.execute_batch(MEMORY_SCOPE_NORM_INDEX)?;
    }
    if !pack_order_present {
        c.execute_batch(MEMORY_SCOPE_NORM_KIND_OBS_INDEX)?;
    }
    if !sessions_by_obs_present {
        c.execute_batch(MEMORY_SESSIONS_BY_OBS_INDEX)?;
    }
    if raw_scope_present {
        // Only saves write cost, so a busy database keeps the index until a later open.
        let _ = c.execute_batch("DROP INDEX IF EXISTS memory_scope");
    }
    if !status_present {
        c.execute_batch(SOURCE_STATUS_INDEX)?;
    }
    if !chunk_line_present {
        c.execute_batch(CHUNK_SOURCE_LINE_INDEX)?;
    }
    if !record_status_present {
        c.execute_batch(crate::records::STATUS_INDEX)?;
    }
    if !record_tech_present {
        // It parses every payload: a damaged row must not stop the store from opening.
        let _ = c.execute_batch(crate::records::TECH_PROJ_INDEX);
    }
    if !session_present {
        let has_session_col: bool = c
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('memories') WHERE name='session')",
            )?
            .query_row([], |r| r.get(0))?;
        if has_session_col {
            c.execute_batch("CREATE INDEX IF NOT EXISTS memory_session ON memories(session)")?;
        }
    }
    if search_fts_needs_canonical_heading {
        upgrade_search_fts_canonical_heading(c)?;
    }
    Ok(())
}

fn finish_open(mut c: Connection, write: bool) -> Result<Connection> {
    c.busy_timeout(BUSY)?;
    c.set_prepared_statement_cache_capacity(128);
    let encrypted = is_encrypted_conn(&c);
    let writable = !c.is_readonly(rusqlite::MAIN_DB)?;
    // Encrypted stores keep the rollback journal, so every open waits on any writer: a long wait there would stall hooks.
    // Only a writable open of an unencrypted store goes through the WAL switch that needs it (#910).
    if write && writable && !encrypted {
        c.busy_timeout(OPEN_BUSY)?;
    }
    if writable && !encrypted {
        let initial_version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if let Some(page_size) = preferred_page_size(initial_version, encrypted) {
            let _ = c.pragma_update(None, "page_size", page_size);
        }
        let mode: String = c
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .unwrap_or_default();
        if !mode.eq_ignore_ascii_case("wal") {
            // Gracefully fall back if the filesystem/VFS does not support WAL.
            let _ = c.query_row("PRAGMA journal_mode=WAL", [], |r| r.get::<_, String>(0));
        }
        let _ = c.pragma_update(None, "synchronous", "NORMAL");
        // Truncate the WAL back to 64 MiB after a checkpoint, so a bulk ingest does not leave it at peak size.
        let _ = c.pragma_update(None, "journal_size_limit", 67_108_864);
    }
    if encrypted {
        // Keep mmap disabled on encrypted SQLCipher connections (#227).
        c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384; PRAGMA mmap_size=0;")?;
    } else {
        c.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA cache_size=-16384;")?;
        let _ = c.pragma_update(None, "mmap_size", preferred_mmap_size(false));
    }
    if writable {
        c.pragma_update(None, "foreign_keys", true)?;
    }
    let version: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version > SCHEMA {
        bail!("unsupported future schema");
    }
    if write && version < SCHEMA {
        let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA {
            bail!("unsupported future schema");
        }
        if version == 0 {
            tx.execute_batch("CREATE TABLE sources(id INTEGER PRIMARY KEY,root TEXT NOT NULL,path TEXT NOT NULL UNIQUE,sha256 TEXT NOT NULL,revision INTEGER NOT NULL,status TEXT NOT NULL,extractor TEXT NOT NULL);
                CREATE TABLE chunks(id INTEGER PRIMARY KEY AUTOINCREMENT,source_id INTEGER NOT NULL REFERENCES sources(id),heading TEXT NOT NULL,page INTEGER,line INTEGER NOT NULL,text TEXT NOT NULL,title TEXT NOT NULL DEFAULT '');")?;
            tx.execute_batch(SEARCH_FTS_SQL)?;
        }
        if version < 2 {
            tx.execute_batch(crate::records::MIGRATION)?;
        }
        if version < 3 {
            tx.execute_batch("CREATE INDEX source_hash ON sources(sha256,status); CREATE INDEX source_status ON sources(status); CREATE INDEX chunk_source ON chunks(source_id);")?;
            tx.execute_batch(CHUNK_SOURCE_LINE_INDEX)?;
        }
        if version < 4 {
            tx.execute_batch(crate::semantic::MIGRATION)?;
        }
        if version < 5 {
            tx.execute_batch(MEMORY_MIGRATION)?;
        }
        if (1..6).contains(&version) {
            tx.execute_batch(
                "DROP TRIGGER IF EXISTS chunks_ai;
                 DROP TRIGGER IF EXISTS chunks_ad;
                 DROP TRIGGER IF EXISTS chunks_au;
                 DROP TRIGGER IF EXISTS sources_status_au;
                 DROP TABLE IF EXISTS search_fts;
                 DROP VIEW IF EXISTS search_fts_content;",
            )?;
            let has_title: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM pragma_table_info('chunks') WHERE name='title')",
                [],
                |r| r.get(0),
            )?;
            if !has_title {
                tx.execute_batch("ALTER TABLE chunks ADD COLUMN title TEXT NOT NULL DEFAULT '';")?;
            }
            tx.execute_batch(SEARCH_FTS_SQL)?;
            tx.execute_batch("INSERT INTO search_fts(search_fts) VALUES('rebuild');")?;
            if version >= 2 {
                tx.execute_batch(
                    "DROP TRIGGER IF EXISTS records_ai;
                     DROP TRIGGER IF EXISTS records_ad;
                     DROP TRIGGER IF EXISTS records_au;
                     DROP TABLE IF EXISTS records_fts;",
                )?;
                tx.execute_batch(crate::records::FTS_SQL)?;
                tx.execute_batch("INSERT INTO records_fts(records_fts) VALUES('rebuild');")?;
            }
        }
        if version < SCHEMA {
            tx.pragma_update(None, "user_version", SCHEMA)?;
        }
        tx.commit()?;
    } else if !write && !(MIN_READ_SCHEMA..=SCHEMA).contains(&version) {
        bail!("schema migration required; run a write command");
    }
    if write && writable {
        ensure_memory_scope_index(&c)?;
        crate::semantic::ensure_embedding_journal(&c)?;
    }
    c.busy_timeout(BUSY)?;
    Ok(c)
}

pub fn stats(c: &Connection) -> Result<Value> {
    database_stats(c, true)
}

pub fn public_stats(c: &Connection) -> Result<Value> {
    database_stats(c, false)
}

fn database_stats(c: &Connection, include_personal: bool) -> Result<Value> {
    let (sources, chunks, embeddings) = if include_personal {
        (String::new(), String::new(), String::new())
    } else {
        let public_chunk = public_chunk_sql();
        (
            format!(
                " WHERE NOT EXISTS (SELECT 1 FROM memories m WHERE m.source_id=s.id AND NOT ({PUBLIC_MEMORY}))"
            ),
            format!(" WHERE {public_chunk}"),
            format!(
                " WHERE e.kind<>'chunk' OR NOT EXISTS (SELECT 1 FROM chunks c WHERE c.id=e.id AND NOT ({public_chunk}))"
            ),
        )
    };
    let mut statuses = serde_json::Map::new();
    let mut source_count = 0;
    let mut s = c.prepare(&format!(
        "SELECT status,count(*) FROM sources s{sources} GROUP BY status"
    ))?;
    for row in s.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
        let (status, n) = row?;
        statuses.insert(status, json!(n));
        source_count += n;
    }
    let count = |sql: &str| c.query_row(sql, [], |r| r.get::<_, i64>(0));
    let schema: i64 = c.pragma_query_value(None, "user_version", |r| r.get(0))?;
    Ok(json!({
        "schema": schema,
        "sqlite_version": c.query_row("SELECT sqlite_version()", [], |r| r.get::<_, String>(0))?,
        "fts5": c.query_row("SELECT sqlite_compileoption_used('ENABLE_FTS5')", [], |r| r.get::<_, bool>(0))?,
        "sources": source_count,
        "source_statuses": statuses,
        "chunks": count(&format!("SELECT count(*) FROM chunks c{chunks}"))?,
        "records": count("SELECT count(*) FROM records")?,
        "semantic": "local_onnx_opt_in",
        "embedding_models": count("SELECT count(*) FROM embedding_models")?,
        "embeddings": count(&format!("SELECT count(*) FROM embeddings e{embeddings}"))?,
    }))
}

pub fn backup(c: &Connection, output: &Path) -> Result<Value> {
    no_links(output)?;
    let cloned = {
        #[cfg(target_os = "macos")]
        {
            platform::try_apfs_backup(c, output)?
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    };
    use std::io::{Read, Seek, SeekFrom};
    let mut digest = Sha256::new();
    let mut buffer = [0_u8; 65536];
    if cloned {
        let mut file = fs::File::open(output)?;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
    } else {
        let parent = output
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let mut temp = tempfile::Builder::new()
            .prefix(".footnote-backup-")
            .tempfile_in(parent)?;
        // SQLite online backup yields a coherent authoritative + derived snapshot.
        // Created 0600 on Unix and auto-removed on any failure before `persist_noclobber`.
        c.backup(
            rusqlite::MAIN_DB,
            temp.path(),
            None::<fn(rusqlite::backup::Progress)>,
        )?;
        let file = temp.as_file_mut();
        file.seek(SeekFrom::Start(0))?;
        loop {
            let n = file.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            digest.update(&buffer[..n]);
        }
        temp.persist_noclobber(output).map_err(|e| e.error)?;
    }
    Ok(json!({"backup":output,"sha256":footnote_core::hex_lower(&digest.finalize())}))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod backup_tests {
    use super::*;

    fn has_backup_temp(dir: &Path) -> bool {
        fs::read_dir(dir).unwrap().flatten().any(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with(".footnote-backup-")
        })
    }

    #[test]
    fn backup_writes_atomically_and_refuses_clobber_without_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src.db");
        let dst = dir.path().join("out.db");
        let c = open(&src, true).unwrap();
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('','a.md','h1',1,'indexed','md')",
            [],
        )
        .unwrap();

        let out = backup(&c, &dst).unwrap();
        assert!(dst.is_file());
        assert!(!has_backup_temp(dir.path()));
        let bytes = fs::read(&dst).unwrap();
        let mut expected = Sha256::new();
        expected.update(&bytes);
        assert_eq!(
            out["sha256"].as_str(),
            Some(footnote_core::hex_lower(&expected.finalize()).as_str())
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let ro = open(&dst, false).unwrap();
        let count: i64 = ro
            .query_row("SELECT count(*) FROM sources", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
        drop(ro);

        // Existing destination must not be clobbered and must leave no temp file behind.
        assert!(backup(&c, &dst).is_err());
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        assert!(!has_backup_temp(dir.path()));

        // Missing parent directory fails cleanly without creating anything.
        let missing = dir.path().join("missing-dir").join("out.db");
        assert!(backup(&c, &missing).is_err());
        assert!(!missing.exists());
    }
}
