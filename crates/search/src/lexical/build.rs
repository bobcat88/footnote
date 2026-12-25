use anyhow::{Context, Result};
use rusqlite::Connection;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicU64, Ordering},
};
use tantivy::{
    Index, IndexWriter, doc,
    schema::{Field, Schema},
};

use super::{
    ANALYZER, SCHEMA_VERSION, analyzer, db_identity,
    filesystem::{corrupt_index_msg, extended, write_built_fresh},
};

/// Writer heap of a bulk build.
pub(super) const WRITER_HEAP: usize = 256_000_000;
/// Smallest budget Tantivy accepts for one writer thread (`MEMORY_BUDGET_NUM_BYTES_MIN`).
pub(super) const WRITER_HEAP_MIN: usize = 15_000_000;
/// Heap set aside per chunk to index: this many chunks fill a bulk build's heap.
const HEAP_PER_CHUNK: usize = 16_000;

static STAGING_SEQ: AtomicU64 = AtomicU64::new(0);

/// Heap for a writer that indexes `chunks` chunks: the batch's own need, between Tantivy's floor and a bulk build's heap.
/// `Index::writer` drops to fewer threads when the budget cannot give each the floor, so a one-chunk append gets one thread
/// and 15 MB instead of up to eight threads and 256 MB.
pub(super) fn writer_heap(chunks: u64) -> usize {
    usize::try_from(chunks)
        .unwrap_or(usize::MAX)
        .saturating_mul(HEAP_PER_CHUNK)
        .clamp(WRITER_HEAP_MIN, WRITER_HEAP)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

/// Path tokens of a crawled URL (`scheme://host/a/b-c/page.html?x#y` -> `"a b c page"`), empty when absent.
pub(super) fn url_slug(url: &str) -> String {
    let trimmed = url.trim();
    let rest = trimmed
        .strip_prefix("https://")
        .or_else(|| trimmed.strip_prefix("http://"))
        .unwrap_or(trimmed);
    let path = rest.split_once('/').map_or("", |(_, p)| p);
    let path = path.split(['?', '#']).next().unwrap_or(path);
    let mut s = path.trim_matches('/');
    for ext in [".html", ".htm", ".md", ".txt"] {
        if let Some(stripped) = s.strip_suffix(ext) {
            s = stripped;
            break;
        }
    }
    if let Some(stripped) = s.strip_suffix("/index") {
        s = stripped;
    } else if s == "index" {
        s = "";
    }
    s.chars()
        .map(|c| if matches!(c, '/' | '-' | '.') { ' ' } else { c })
        .collect()
}

#[derive(Clone, Copy)]
pub(super) struct SchemaFields {
    pub(super) id: Field,
    pub(super) body: Field,
    pub(super) url: Field,
}

pub(super) struct CommitOutcome {
    pub(super) committed: bool,
    pub(super) has_sources: Option<bool>,
}

pub(super) fn has_sources_table(c: &Connection) -> bool {
    c.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='sources')",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

pub(super) fn has_title_column(c: &Connection) -> bool {
    c.prepare_cached("SELECT EXISTS(SELECT 1 FROM pragma_table_info('chunks') WHERE name='title')")
        .and_then(|mut s| s.query_row([], |r| r.get(0)))
        .unwrap_or(false)
}

pub(super) fn chunks_range_sql(has_sources: bool, has_title: bool) -> &'static str {
    match (has_sources, has_title) {
        (true, true) => {
            "SELECT c.id, COALESCE(c.title, ''), c.heading, c.text, COALESCE(s.path, '') \
             FROM chunks c LEFT JOIN sources s ON s.id = c.source_id \
             WHERE c.id > ?1 AND c.id <= ?2 ORDER BY c.id"
        }
        (true, false) => {
            "SELECT c.id, '', c.heading, c.text, COALESCE(s.path, '') \
             FROM chunks c LEFT JOIN sources s ON s.id = c.source_id \
             WHERE c.id > ?1 AND c.id <= ?2 ORDER BY c.id"
        }
        (false, true) => {
            "SELECT id, COALESCE(title, ''), heading, text, '' \
             FROM chunks WHERE id > ?1 AND id <= ?2 ORDER BY id"
        }
        (false, false) => {
            "SELECT id, '', heading, text, '' FROM chunks WHERE id > ?1 AND id <= ?2 ORDER BY id"
        }
    }
}

pub(super) fn indexed_body(title: &str, heading: &str, text: &str) -> String {
    let heading = crate::store::canonical_heading(title, heading);
    format!("{heading}\n{text}")
}

fn add_chunks(
    c: &Connection,
    writer: &mut IndexWriter,
    fields: SchemaFields,
    after: i64,
    up_to: i64,
    has_sources: bool,
) -> Result<()> {
    if up_to <= after {
        return Ok(());
    }
    let SchemaFields { id, body, url } = fields;
    let has_title = has_title_column(c);
    let mut urls = crate::store::Urls::new();
    let mut s = c.prepare_cached(chunks_range_sql(has_sources, has_title))?;
    let mut rows = s.query([after, up_to])?;
    while let Some(r) = rows.next()? {
        let cid = r.get::<_, i64>(0)?;
        let title = r.get_ref(1)?.as_str()?;
        let heading = r.get_ref(2)?.as_str()?;
        let text = r.get_ref(3)?.as_str()?;
        let path = r.get_ref(4)?.as_str()?;
        let slug = if path.is_empty() {
            String::new()
        } else {
            crate::store::source_url(path, &mut urls)
                .map(|u| url_slug(&u))
                .unwrap_or_default()
        };
        writer.add_document(doc!(
            id => cid as u64,
            body => indexed_body(title, heading, text),
            url => slug
        ))?;
    }
    Ok(())
}

fn commit_with_seq(writer: &mut IndexWriter, seq: i64) -> Result<()> {
    let mut commit = writer.prepare_commit()?;
    let payload = serde_json::json!({
        "built_seq": seq,
        "analyzer": ANALYZER,
        "schema": SCHEMA_VERSION,
    })
    .to_string();
    commit.set_payload(&payload);
    commit.commit()?;
    Ok(())
}

pub(super) fn payload_seq(metas: &tantivy::IndexMeta, dir: &Path) -> Result<Option<i64>> {
    let Some(raw) = metas.payload.as_deref() else {
        return Ok(None);
    };
    let v: serde_json::Value = serde_json::from_str(raw)
        .with_context(|| corrupt_index_msg("commit payload", dir, dir, None))?;
    let seq = v["built_seq"].as_i64().with_context(|| {
        corrupt_index_msg("commit payload", dir, dir, Some("missing built_seq"))
    })?;
    if v["analyzer"] != ANALYZER || v["schema"].as_u64() != Some(SCHEMA_VERSION) {
        anyhow::bail!(
            "{}",
            corrupt_index_msg("commit payload", dir, dir, Some("analyzer/schema mismatch"))
        );
    }
    Ok(Some(seq))
}

pub(super) fn staging_prefix(dir: &Path) -> std::ffi::OsString {
    let mut prefix = dir
        .file_name()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| std::ffi::OsString::from("tantivy"));
    prefix.push(".tmp-");
    prefix
}

struct StagingGuard(Option<PathBuf>);

impl StagingGuard {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for StagingGuard {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn cleanup_stale_staging(dir: &Path) {
    let ext_dir = extended(dir).unwrap_or_else(|_| dir.to_path_buf());
    let parent = parent_dir(&ext_dir);
    let prefix = staging_prefix(&ext_dir);
    let prefix_bytes = prefix.as_encoded_bytes();
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.as_encoded_bytes().starts_with(prefix_bytes)
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn next_staging_dir(dir: &Path) -> Result<PathBuf> {
    let ext_dir = extended(dir)?;
    let parent = parent_dir(&ext_dir);
    let prefix = staging_prefix(&ext_dir);
    let pid = std::process::id();
    loop {
        let n = STAGING_SEQ.fetch_add(1, Ordering::Relaxed);
        let mut name = prefix.clone();
        name.push(format!("{pid}-{n}"));
        let candidate = parent.join(name);
        footnote_core::no_links(&candidate)?;
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
}

pub(super) fn is_writer_locked(dir: &Path) -> bool {
    let ext_dir = extended(dir).unwrap_or_else(|_| dir.to_path_buf());
    let lock_path = ext_dir.join(".tantivy-writer.lock");
    let Ok(file) = fs::OpenOptions::new().write(true).open(&lock_path) else {
        return false;
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            false
        }
        Err(fs::TryLockError::WouldBlock) => true,
        Err(_) => false,
    }
}

pub(super) fn index_chunks_and_commit(
    c: &Connection,
    index: &Index,
    fields: SchemaFields,
    after: i64,
    seq: i64,
    known_has_sources: Option<bool>,
) -> Result<CommitOutcome> {
    let chunks: i64 = if seq > after {
        c.query_row(
            "SELECT count(*) FROM chunks WHERE id>?1 AND id<=?2",
            [after, seq],
            |r| r.get(0),
        )
        .unwrap_or(i64::MAX)
    } else {
        0
    };
    if chunks == 0 {
        return Ok(CommitOutcome {
            committed: false,
            has_sources: known_has_sources,
        });
    }
    let has_sources = known_has_sources.unwrap_or_else(|| has_sources_table(c));
    let heap = writer_heap(chunks.max(0) as u64);
    let mut writer: IndexWriter = if heap == WRITER_HEAP_MIN {
        let options = tantivy::indexer::IndexWriterOptions::builder()
            .num_worker_threads(1)
            .num_merge_threads(1)
            .memory_budget_per_thread(WRITER_HEAP_MIN)
            .build();
        index
            .writer_with_options(options)
            .context("lexical index is locked")?
    } else {
        index.writer(heap).context("lexical index is locked")?
    };
    let mut policy = tantivy::merge_policy::LogMergePolicy::default();
    policy.set_min_num_segments(8);
    policy.set_min_layer_size(64);
    writer.set_merge_policy(Box::new(policy));
    if let Err(err) = add_chunks(c, &mut writer, fields, after, seq, has_sources)
        .and_then(|()| commit_with_seq(&mut writer, seq))
    {
        let _ = writer.wait_merging_threads();
        return Err(err);
    }
    writer.wait_merging_threads()?;
    Ok(CommitOutcome {
        committed: true,
        has_sources: Some(has_sources),
    })
}

pub(super) fn build_fresh_in_staging(
    c: &Connection,
    dir: &Path,
    schema: Schema,
    fields: SchemaFields,
    seq: i64,
) -> Result<(Index, Option<bool>)> {
    let ext_dir = extended(dir)
        .with_context(|| format!("publish derived lexical index at {}", dir.display()))?;
    cleanup_stale_staging(&ext_dir);
    let staging = next_staging_dir(&ext_dir)?;
    let mut guard = StagingGuard(Some(staging.clone()));
    crate::state::ensure_private_dir(&staging)?;
    let has_sources = {
        let index = Index::create_in_dir(&staging, schema).context("create lexical index")?;
        index.tokenizers().register(ANALYZER, analyzer());
        index_chunks_and_commit(c, &index, fields, 0, seq, None)?.has_sources
    };
    write_built_fresh(&staging, seq, db_identity(c)?)?;
    footnote_core::state::rename_retrying(
        &staging,
        &ext_dir,
        std::time::Duration::from_millis(250),
    )
    .with_context(|| format!("publish derived lexical index at {}", dir.display()))?;
    guard.disarm();
    #[cfg(not(windows))]
    if let Ok(d) = fs::File::open(parent_dir(&ext_dir)) {
        // lint-ignore: let-underscore-write - best-effort parent directory sync after atomic index publish
        let _ = d.sync_all();
    }
    let index =
        Index::open_in_dir(&ext_dir).with_context(|| corrupt_index_msg("", dir, dir, None))?;
    index.tokenizers().register(ANALYZER, analyzer());
    Ok((index, has_sources))
}
