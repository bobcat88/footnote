//! Permanent removal of memory rows (#1272). Unlike `forget` and `archive_memory`, nothing here can be restored.
//! The caller owns exclusivity, index rebuilds, compaction and verification (`footnote memory-clean --purge`).

use super::{Connection, Context, OptionalExtension, Result, has_table, hash, params};
use crate::store_ops::{memory_heading, memory_source};

/// What a purge of some memories removes, read before anything is deleted.
#[derive(Default)]
pub struct PurgePlan {
    sources: Vec<i64>,
    chunks: Vec<i64>,
    /// Text of every purged chunk, for verification.
    pub texts: Vec<String>,
    /// Keys of the purged chunks in the global embedding cache, under every scope heading the store knows.
    pub cache_keys: Vec<String>,
    /// Ids of other memories linked to a purged one, or quoting its whole text: they may hold the same secret.
    pub related: Vec<i64>,
}

/// Read what purging memories `ids` removes. Any unknown id fails the whole plan.
pub fn plan_purge(c: &Connection, ids: &[i64]) -> Result<PurgePlan> {
    let mut plan = PurgePlan::default();
    for &id in ids {
        let (source, _) = memory_source(c, id, false)?;
        if !plan.sources.contains(&source) {
            plan.sources.push(source);
        }
    }
    let mut scopes: Vec<String> = c
        .prepare("SELECT DISTINCT scope FROM memories")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    scopes.push("global".into());
    let mut related = std::collections::BTreeSet::new();
    for &source in &plan.sources {
        let (kind, observed): (String, String) = c
            .query_row(
                "SELECT kind, observed_at FROM memories WHERE source_id=?1",
                [source],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .context("memory row")?;
        let chunks: Vec<(i64, String, String)> = c
            .prepare("SELECT id, heading, text FROM chunks WHERE source_id=?1")?
            .query_map([source], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        for (chunk, heading, text) in chunks {
            plan.chunks.push(chunk);
            plan.cache_keys
                .push(hash(format!("{heading}\n{text}").as_bytes()));
            for scope in &scopes {
                let heading = memory_heading(&kind, scope, &observed);
                plan.cache_keys
                    .push(hash(format!("{heading}\n{text}").as_bytes()));
            }
            related.extend(ids_where(
                c,
                "SELECT source_id FROM chunks WHERE instr(text, ?1) > 0",
                params![text],
            )?);
            plan.texts.push(text);
        }
        related.extend(ids_where(
            c,
            "SELECT source_id FROM memories WHERE supersedes=?1
             UNION SELECT supersedes FROM memories WHERE source_id=?1 AND supersedes IS NOT NULL",
            params![source],
        )?);
        if has_table(c, "memory_merges")? {
            related.extend(ids_where(
                c,
                "SELECT source_id FROM memory_merges WHERE merged_id=?1
                 UNION SELECT merged_id FROM memory_merges WHERE source_id=?1",
                params![source],
            )?);
        }
    }
    for source in related {
        if plan.sources.contains(&source) {
            continue;
        }
        let chunk: Option<i64> = c
            .query_row(
                "SELECT min(c.id) FROM chunks c JOIN memories m ON m.source_id=c.source_id WHERE c.source_id=?1",
                [source],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        plan.related.extend(chunk);
    }
    plan.cache_keys.sort_unstable();
    plan.cache_keys.dedup();
    Ok(plan)
}

fn ids_where(c: &Connection, sql: &str, args: impl rusqlite::Params) -> Result<Vec<i64>> {
    Ok(c.prepare(sql)?
        .query_map(args, |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Delete every row of the planned memories in one transaction and rebuild the FTS5 index, so no segment keeps their terms.
/// Freed pages still hold the bytes until the caller vacuums.
pub fn purge_rows(c: &mut Connection, plan: &PurgePlan) -> Result<()> {
    // (table, column holding a source id)
    const BY_SOURCE: &[(&str, &str)] = &[
        ("memory_tags", "source_id"),
        ("memory_anchors", "source_id"),
        ("memory_origin", "source_id"),
        ("memory_saved_at", "source_id"),
        ("memory_handoff_context", "source_id"),
        ("memory_recurrences", "source_id"),
        ("memory_guarded_at", "source_id"),
        ("memory_anchor_history", "source_id"),
        ("memory_merges", "merged_id"),
        ("memory_merges", "source_id"),
        ("memory_usefulness_feedback", "source_id"),
        ("memory_consolidation_suggestions", "source_id"),
        ("memory_typed_relations", "from_source_id"),
        ("memory_typed_relations", "to_source_id"),
        ("async_embed_queue", "source_id"),
    ];
    let tx = c.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    crate::metadata::ensure_candidate_generation(&tx)?;
    let embeddings = has_table(&tx, "embeddings")?;
    for &chunk in &plan.chunks {
        if embeddings {
            tx.execute(
                "DELETE FROM embeddings WHERE kind='chunk' AND id=?1",
                [chunk],
            )?;
        }
        if has_table(&tx, "memory_consolidation_suggestions")? {
            tx.execute(
                "DELETE FROM memory_consolidation_suggestions WHERE partner_memory_id=?1",
                [chunk],
            )?;
        }
    }
    for &source in &plan.sources {
        for (table, column) in BY_SOURCE {
            if has_table(&tx, table)? {
                tx.execute(&format!("DELETE FROM {table} WHERE {column}=?1"), [source])?;
            }
        }
        if has_table(&tx, "memory_usefulness_feedback")? {
            tx.execute(
                "UPDATE memory_usefulness_feedback SET evidence_source_id=NULL, evidence_sha256=NULL
                 WHERE evidence_source_id=?1",
                [source],
            )?;
        }
        tx.execute(
            "UPDATE memories SET supersedes=NULL WHERE supersedes=?1",
            [source],
        )?;
        // Chunks go while their source row still says whether FTS5 indexed them.
        tx.execute("DELETE FROM chunks WHERE source_id=?1", [source])?;
        tx.execute("DELETE FROM memories WHERE source_id=?1", [source])?;
        tx.execute("DELETE FROM sources WHERE id=?1", [source])?;
    }
    // Queued save hints quote other memories, and errors may quote text; both are advisory.
    if has_table(&tx, "async_embed_queue")? {
        tx.execute(
            "UPDATE async_embed_queue SET hints_json=NULL, last_error=NULL",
            [],
        )?;
    }
    tx.commit()?;
    Ok(())
}
