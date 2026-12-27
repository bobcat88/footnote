//! Rebuild planning: scan live chunks/records, reuse donor or cached vectors, and list removals.
use super::super::{
    chunk_signature, chunk_text, identity, old_chunk_signature, record_signature, record_text,
    stored_helper,
};
use super::execute::apply_model_writes;
use super::{IN_BATCH_SIZE, in_placeholders};
use crate::manifest::ModelManifest;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

pub(in crate::semantic) struct PendingEntry {
    pub(in crate::semantic) kind: String,
    pub(in crate::semantic) id: i64,
    pub(in crate::semantic) signature: String,
    /// `None` for a chunk: its text is read from the database when the entry is encoded (#1118).
    pub(in crate::semantic) text: Option<String>,
    pub(in crate::semantic) cacheable: bool,
}

/// An indexed chunk with the text the encoder sees and its content signature.
pub(super) struct ScannedChunk {
    pub(in crate::semantic) id: i64,
    pub(super) sha: String,
    pub(super) revision: i64,
    pub(in crate::semantic) text: String,
    pub(in crate::semantic) signature: String,
}

/// An indexed chunk's id and signature, without its text.
pub(super) struct SignedChunk {
    pub(super) id: i64,
    pub(super) signature: String,
}

/// `CROSS JOIN` keeps `chunks` outer, so rows come in id order without a temp sort (#965).
const SCAN_CHUNKS_SQL: &str = "SELECT c.id,s.sha256,s.revision,c.heading,c.text FROM chunks c CROSS JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' ORDER BY c.id";

/// Every chunk of an indexed source in id order, with its embedding text and signature.
pub(super) fn scan_chunks(
    c: &Connection,
    mut each: impl FnMut(ScannedChunk) -> Result<()>,
) -> Result<()> {
    let mut s = c.prepare(SCAN_CHUNKS_SQL)?;
    let mut rows = s.query([])?;
    while let Some(r) = rows.next()? {
        let (id, sha, revision, heading, text): (i64, String, i64, String, String) =
            (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?);
        let text = chunk_text(&heading, &text);
        let signature = chunk_signature(&text);
        each(ScannedChunk {
            id,
            sha,
            revision,
            text,
            signature,
        })?;
    }
    Ok(())
}

/// The current text of the given indexed chunks, as `chunk_text` builds it, keyed by id. Read per encode batch so the
/// rebuild holds only one batch of chunk text at a time (#1118).
pub(super) fn load_chunk_texts(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, String>> {
    let mut out = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(IN_BATCH_SIZE) {
        let sql = format!(
            "SELECT c.id,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' AND c.id IN ({})",
            in_placeholders(batch.len())
        );
        let mut s = c.prepare(&sql)?;
        let mut rows = s.query(rusqlite::params_from_iter(batch.iter()))?;
        while let Some(r) = rows.next()? {
            let (id, heading, text): (i64, String, String) = (r.get(0)?, r.get(1)?, r.get(2)?);
            out.insert(id, chunk_text(&heading, &text));
        }
    }
    Ok(out)
}

/// The signature a chunk's stored vector had before 17 Nov 2026, read from the database for one chunk; `None` if the chunk is
/// no longer indexed.
pub(super) fn old_signature_of(c: &Connection, id: i64) -> Result<Option<String>> {
    let row: Option<(String, i64, String, String)> = c
        .prepare_cached(
            "SELECT s.sha256,s.revision,c.heading,c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE c.id=?1 AND s.status='indexed'",
        )?
        .query_row([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .optional()?;
    Ok(row.map(|(sha, revision, heading, text)| {
        old_chunk_signature(&sha, revision, &chunk_text(&heading, &text))
    }))
}

pub(in crate::semantic) fn personal_chunk_set(c: &Connection) -> Result<HashSet<i64>> {
    if !crate::store::table_exists(c, "memories")? {
        return Ok(HashSet::new());
    }
    crate::store::personal_chunk_ids(c)
}

/// Verify model artifact SHA-256 hashes against `manifest.json` without allocating an encoder session (#77).
pub(super) fn verify_model_files(model: &Path, manifest_json: &str) -> Result<()> {
    let parsed = ModelManifest::parse(manifest_json)?;
    let runtime = parsed.runtime.as_str();
    if runtime == "llama.cpp" {
        if cfg!(not(feature = "llama")) {
            bail!("this build has no llama.cpp support; rebuild with --features llama");
        }
    } else if runtime != "onnx" {
        bail!("unsupported embedding runtime: {runtime}");
    }
    parsed
        .dimension_in_range()
        .context("manifest lists no valid dimension")?;
    for name in crate::encoder::files(runtime) {
        let path = model.join(name);
        let expected = parsed
            .file_hash(name)
            .context("manifest lists no hash for a model file")?;
        crate::encoder::verify_file_hash(&path, expected, name)?;
    }
    Ok(())
}

pub(super) fn fetch_chunk_vectors_by_ids(
    c: &Connection,
    identity: &str,
    ids: &[i64],
) -> Result<HashMap<i64, Vec<u8>>> {
    let mut out = HashMap::with_capacity(ids.len());
    for batch in ids.chunks(IN_BATCH_SIZE) {
        let sql = format!(
            "SELECT id,vector FROM embeddings WHERE model=?1 AND kind='chunk' AND id IN ({})",
            in_placeholders(batch.len())
        );
        let mut s = c.prepare(&sql)?;
        let mut params_vec: Vec<&dyn rusqlite::ToSql> = Vec::with_capacity(1 + batch.len());
        params_vec.push(&identity);
        for id in batch {
            params_vec.push(id);
        }
        let mut rows = s.query(rusqlite::params_from_iter(params_vec))?;
        while let Some(r) = rows.next()? {
            out.insert(r.get::<_, i64>(0)?, r.get::<_, Vec<u8>>(1)?);
        }
    }
    Ok(out)
}

/// A chunk with no reusable vector: `(id, signature, cacheable)`, where `cacheable` says the global cache may serve or keep it.
pub(in crate::semantic) type UnmatchedChunk = (i64, String, bool);

/// What one model's rebuild has to do, decided before anything is written.
pub(in crate::semantic) struct ModelSyncPlan {
    pub(in crate::semantic) identity: String,
    pub(in crate::semantic) manifest: String,
    pub(in crate::semantic) dim: usize,
    /// New model or changed recipe: every vector stored under this identity is dropped first.
    pub(in crate::semantic) need_model_reset: bool,
    /// Vectors kept as they are whose signature moves to the current form.
    pub(in crate::semantic) sig_updates: Vec<(i64, String)>,
    /// Vectors copied from another chunk with the same text, or from the global cache.
    pub(in crate::semantic) reused_copies: Vec<(i64, String, Vec<u8>)>,
    /// Stored vectors whose chunk or record is gone.
    pub(in crate::semantic) removals: Vec<(String, i64)>,
    /// Entries to encode: chunks first, then records.
    pub(in crate::semantic) pending: Vec<PendingEntry>,
    /// Live chunks and records.
    pub(in crate::semantic) total: usize,
    pub(in crate::semantic) reused: usize,
    pub(in crate::semantic) cache_hits: usize,
    pub(in crate::semantic) cache_misses: usize,
}

impl ModelSyncPlan {
    /// Whether the model header writes (reset, signature updates, reused copies) have nothing to do.
    pub(super) fn header_clean(&self) -> bool {
        !self.need_model_reset && self.sig_updates.is_empty() && self.reused_copies.is_empty()
    }

    pub(super) fn write_header(&self, tx: &Connection, helper: &str) -> Result<()> {
        apply_model_writes(
            tx,
            &self.identity,
            &self.manifest,
            helper,
            self.dim,
            self.need_model_reset,
            &self.sig_updates,
            &self.reused_copies,
        )
    }

    /// Serve the cacheable `unmatched` chunks from the global cache where it holds them; the rest go to `pending`, ahead of the
    /// records already there.
    pub(super) fn take_unmatched(
        &mut self,
        unmatched: Vec<UnmatchedChunk>,
        cache: Option<&crate::embed_cache::EmbedCache>,
        helper: &str,
        mut journal_meta: Option<&mut super::super::journal::JournalPlanMeta>,
    ) {
        let mut chunks: Vec<PendingEntry> = Vec::new();
        if let Some(cache) = cache {
            let lookup_keys: Vec<&str> = unmatched
                .iter()
                .filter(|(_, _, ok)| *ok)
                .map(|(_, sig, _)| sig.as_str())
                .collect();
            let mut lookup = cache.get_batch(&self.identity, helper, self.dim, &lookup_keys);
            drop(lookup_keys);
            if let Some(err) = lookup.error {
                eprintln!("embedding cache lookup failed, re-encoding chunks: {err}");
            }
            let is_last: Vec<bool> = if lookup.hits.is_empty() {
                Vec::new()
            } else {
                let mut seen: HashSet<&str> = HashSet::with_capacity(lookup.hits.len());
                let mut last = vec![false; unmatched.len()];
                for (i, (_, sig, cacheable)) in unmatched.iter().enumerate().rev() {
                    if *cacheable && lookup.hits.contains_key(sig.as_str()) && seen.insert(sig) {
                        last[i] = true;
                    }
                }
                last
            };
            for (i, (id, signature, cacheable)) in unmatched.into_iter().enumerate() {
                let vector = if cacheable && !lookup.hits.is_empty() {
                    if is_last[i] {
                        lookup.hits.remove(&signature)
                    } else {
                        lookup.hits.get(&signature).cloned()
                    }
                } else {
                    None
                };
                if let Some(vector) = vector {
                    if let Some(meta) = journal_meta.as_deref_mut() {
                        meta.record_cache_hit(id);
                    }
                    self.reused_copies.push((id, signature, vector));
                    self.reused += 1;
                    self.cache_hits += 1;
                } else {
                    if cacheable {
                        self.cache_misses += 1;
                    }
                    chunks.push(PendingEntry {
                        kind: "chunk".into(),
                        id,
                        signature,
                        text: None,
                        cacheable,
                    });
                }
            }
        } else {
            for (id, signature, _) in unmatched {
                chunks.push(PendingEntry {
                    kind: "chunk".into(),
                    id,
                    signature,
                    text: None,
                    cacheable: false,
                });
            }
        }
        self.pending.splice(0..0, chunks);
    }
}

/// Stage 1 of a model's rebuild: read what is stored for `model`, match every live chunk and record against it, and list what
/// must be written, copied, removed or encoded. Chunks without a reusable vector come back apart, for the global cache.
pub(super) fn plan_model(
    c: &Connection,
    model: &Path,
    helper: &str,
    db_encrypted: bool,
    personal_ids: &HashSet<i64>,
    scanned: Option<&[SignedChunk]>,
) -> Result<(ModelSyncPlan, Vec<UnmatchedChunk>)> {
    let (identity, manifest) = identity(model)?;
    let dim = ModelManifest::parse(&manifest)?
        .dimension_in_range()
        .context("manifest lists no valid dimension")?;
    let need_model_reset = stored_helper(c, &identity)?.as_deref() != Some(helper);
    // Kind as in `Matrix::keys`: 0 = chunk, 1 = record.
    let mut have: HashMap<(u8, i64), Arc<str>> = HashMap::new();
    // Map text signature -> donor chunk id without reading every vector blob into RAM up front (#208).
    let mut sig_to_id: HashMap<Arc<str>, i64> = HashMap::new();
    if !need_model_reset {
        let mut s = c.prepare("SELECT kind,id,signature FROM embeddings WHERE model=?1")?;
        for row in s.query_map([&identity], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))? {
            let (kind, id, signature): (String, i64, String) = row?;
            let sig: Arc<str> = Arc::from(signature);
            let kind = match kind.as_str() {
                "chunk" => {
                    sig_to_id.entry(Arc::clone(&sig)).or_insert(id);
                    0
                }
                "record" => 1,
                _ => bail!("unknown embedding kind; cannot safely rebuild this model"),
            };
            have.insert((kind, id), sig);
        }
    }
    let mut live: HashSet<(u8, i64)> = HashSet::new();
    let mut reused = 0usize;
    let mut sig_updates: Vec<(i64, String)> = Vec::new();
    let mut reused_donors: Vec<(i64, String, i64)> = Vec::new();
    let mut reused_copies: Vec<(i64, String, Vec<u8>)> = Vec::new();
    let mut unmatched: Vec<UnmatchedChunk> = Vec::new();
    {
        // `old` gives the signature the chunk's stored vector would carry in the form before 17 Nov 2026; it is asked for only
        // when a stored vector differs from the current signature.
        let mut classify =
            |id: i64, signature: &str, old: &dyn Fn() -> Result<Option<String>>| -> Result<()> {
                live.insert((0, id));
                let current = have.get(&(0, id)).map(|s| s.as_ref());
                if current == Some(signature) {
                    reused += 1;
                } else if current.is_some() && old()?.as_deref() == current {
                    sig_updates.push((id, signature.to_owned()));
                    reused += 1;
                } else if let Some(&donor_id) = sig_to_id.get(signature) {
                    reused_donors.push((id, signature.to_owned(), donor_id));
                    reused += 1;
                } else {
                    let cacheable = !db_encrypted && !personal_ids.contains(&id);
                    unmatched.push((id, signature.to_owned(), cacheable));
                }
                Ok(())
            };
        if let Some(scanned) = scanned {
            // Several models: the signatures were computed once above; text is read only for the old-form check.
            for ch in scanned {
                classify(ch.id, &ch.signature, &|| old_signature_of(c, ch.id))?;
            }
        } else {
            // One model: stream the rows, so a warm corpus never sits in memory.
            scan_chunks(c, |ch| {
                classify(ch.id, &ch.signature, &|| {
                    Ok(Some(old_chunk_signature(&ch.sha, ch.revision, &ch.text)))
                })
            })?;
        }
    }
    drop(sig_to_id);
    if !reused_donors.is_empty() {
        let mut donor_ids: Vec<i64> = reused_donors.iter().map(|(_, _, d)| *d).collect();
        donor_ids.sort_unstable();
        donor_ids.dedup();
        let vectors = fetch_chunk_vectors_by_ids(c, &identity, &donor_ids)?;
        for (id, signature, donor_id) in reused_donors {
            if let Some(vector) = vectors.get(&donor_id) {
                reused_copies.push((id, signature, vector.clone()));
            } else {
                anyhow::bail!("missing reused embedding vector for chunk {donor_id}");
            }
        }
    }
    let mut pending: Vec<PendingEntry> = Vec::new();
    {
        let mut s =
            c.prepare("SELECT id,payload_sha256,revision,payload FROM records ORDER BY id")?;
        let mut rows = s.query([])?;
        while let Some(r) = rows.next()? {
            let (id, sha, revision, payload): (i64, String, i64, String) =
                (r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?);
            let signature = record_signature(&sha, revision);
            live.insert((1, id));
            if have.get(&(1, id)).map(|s| s.as_ref()) == Some(signature.as_str()) {
                reused += 1;
            } else {
                pending.push(PendingEntry {
                    kind: "record".into(),
                    id,
                    signature,
                    text: Some(record_text(&payload)?),
                    cacheable: false,
                });
            }
        }
    }
    let total = live.len();
    let removals: Vec<(String, i64)> = have
        .keys()
        .filter(|k| !live.contains(*k))
        .map(|&(k, id)| ((if k == 1 { "record" } else { "chunk" }).to_string(), id))
        .collect();
    Ok((
        ModelSyncPlan {
            identity,
            manifest,
            dim,
            need_model_reset,
            sig_updates,
            reused_copies,
            removals,
            pending,
            total,
            reused,
            cache_hits: 0,
            cache_misses: 0,
        },
        unmatched,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scan_chunks_reads_in_id_order_without_a_temp_sort() {
        let dir = tempfile::tempdir().unwrap();
        let c = crate::store::open(&dir.path().join("scan.db"), true).unwrap();
        let plan: Vec<String> = c
            .prepare(&format!("EXPLAIN QUERY PLAN {SCAN_CHUNKS_SQL}"))
            .unwrap()
            .query_map([], |r| r.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }
}
