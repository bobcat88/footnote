//! Pure-Rust Model2Vec static lookup embedding benchmark & parity tests (Issue #52).
#![allow(clippy::unwrap_used, clippy::expect_used)]
//!
//! Uses only existing `footnote-search` dependencies (`tokenizers`, `tantivy`, `rusqlite`,
//! `serde`, `serde_json`, `footnote_core`, `tempfile`, `anyhow`) with zero `Cargo.toml` changes.
//!
//! Unit tests run with `cargo test --locked -p footnote-search --test model2vec_bench`.
//! Benchmarks are `#[ignore]` and gated behind `FOOTNOTE_RUN_BENCHES=1`.

use std::collections::{BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

use anyhow::{Context, Result, anyhow, bail, ensure};
use rusqlite::{Connection, params};
use serde_json::Value;
use tokenizers::{Tokenizer, TruncationParams};

const POOL: usize = 100;
const ALPHA: f64 = 0.55;
const LEX_SHORTLIST: usize = 1000;
const MAX_SEQ_LEN: usize = 512;

fn env_enabled() -> bool {
    std::env::var("FOOTNOTE_RUN_BENCHES").is_ok_and(|v| v == "1")
}

// ---- Bounds-checked F32 safetensors parser & Model2Vec StaticModel encoder ----

struct StaticModel {
    name: String,
    vocab_size: usize,
    dim: usize,
    weights: Vec<f32>,
    tokenizer: Tokenizer,
    unk_token_id: Option<u32>,
    safetensors_bytes: u64,
    tokenizer_bytes: u64,
}

fn parse_safetensors_f32(bytes: &[u8]) -> Result<(usize, usize, Vec<f32>)> {
    ensure!(bytes.len() >= 8, "safetensors file too small");
    let header_len = usize::try_from(u64::from_le_bytes(bytes[..8].try_into()?))
        .context("safetensors header length overflows usize")?;
    let data_base = 8usize
        .checked_add(header_len)
        .filter(|&end| end <= bytes.len())
        .context("safetensors header extends past EOF")?;
    let header: Value =
        serde_json::from_slice(&bytes[8..data_base]).context("parse safetensors JSON header")?;
    let emb = header
        .get("embeddings")
        .context("safetensors header missing `embeddings` tensor")?;
    let dtype = emb["dtype"].as_str().unwrap_or_default();
    ensure!(
        dtype == "F32",
        "expected F32 embeddings tensor, got {dtype}"
    );
    let shape = emb["shape"]
        .as_array()
        .context("embeddings tensor missing shape")?;
    ensure!(shape.len() == 2, "expected 2D embeddings shape");
    let vocab_size = usize::try_from(shape[0].as_u64().context("invalid vocab_size")?)?;
    let dim = usize::try_from(shape[1].as_u64().context("invalid dim")?)?;
    ensure!(vocab_size > 0 && dim > 0, "empty embeddings matrix");

    let offsets = emb["data_offsets"]
        .as_array()
        .context("embeddings tensor missing data_offsets")?;
    ensure!(offsets.len() == 2, "invalid data_offsets");
    let start = usize::try_from(offsets[0].as_u64().context("invalid start offset")?)?;
    let end = usize::try_from(offsets[1].as_u64().context("invalid end offset")?)?;
    ensure!(start <= end, "inverted data_offsets");
    let expected_bytes = vocab_size
        .checked_mul(dim)
        .and_then(|n| n.checked_mul(4))
        .context("embeddings byte size overflow")?;
    ensure!(
        end - start == expected_bytes,
        "embeddings byte length mismatch: {} != {expected_bytes}",
        end - start
    );
    let abs_start = data_base
        .checked_add(start)
        .context("start offset overflow")?;
    let abs_end = data_base.checked_add(end).context("end offset overflow")?;
    ensure!(
        abs_end <= bytes.len(),
        "embeddings slice {abs_end} exceeds file len {}",
        bytes.len()
    );

    let mut weights = Vec::with_capacity(vocab_size * dim);
    for &chunk in bytes[abs_start..abs_end].as_chunks::<4>().0 {
        weights.push(f32::from_le_bytes(chunk));
    }
    Ok((vocab_size, dim, weights))
}

fn extract_unk_token_id(tok_json: &Value, tokenizer: &Tokenizer) -> Option<u32> {
    if let Some(tok) = tok_json["model"]["unk_token"].as_str() {
        return tokenizer.token_to_id(tok);
    }
    tok_json["model"]["unk_id"]
        .as_u64()
        .and_then(|id| u32::try_from(id).ok())
}

impl StaticModel {
    fn load(dir: &Path) -> Result<Self> {
        let name = dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("model")
            .to_owned();
        let st_bytes = fs::read(dir.join("model.safetensors"))
            .with_context(|| format!("read {}/model.safetensors", dir.display()))?;
        let tok_bytes = fs::read(dir.join("tokenizer.json"))
            .with_context(|| format!("read {}/tokenizer.json", dir.display()))?;
        let safetensors_bytes = st_bytes.len() as u64;
        let tokenizer_bytes = tok_bytes.len() as u64;

        let (vocab_size, dim, weights) = parse_safetensors_f32(&st_bytes)?;
        let tok_json: Value = serde_json::from_slice(&tok_bytes)?;
        let mut tokenizer =
            Tokenizer::from_bytes(&tok_bytes).map_err(|e| anyhow!("load tokenizer: {e}"))?;
        let unk_token_id = extract_unk_token_id(&tok_json, &tokenizer);
        tokenizer.with_padding(None);
        tokenizer
            .with_truncation(Some(TruncationParams {
                max_length: MAX_SEQ_LEN,
                ..Default::default()
            }))
            .map_err(|e| anyhow!("set truncation: {e}"))?;

        Ok(Self {
            name,
            vocab_size,
            dim,
            weights,
            tokenizer,
            unk_token_id,
            safetensors_bytes,
            tokenizer_bytes,
        })
    }

    fn encode(&self, text: &str) -> Result<Vec<f32>> {
        let enc = self
            .tokenizer
            .encode(text, false)
            .map_err(|e| anyhow!("tokenize error: {e}"))?;
        let mut acc = vec![0.0f64; self.dim];
        let mut count = 0usize;
        for &id in enc.get_ids() {
            if self.unk_token_id == Some(id) {
                continue;
            }
            let idx = id as usize;
            if idx >= self.vocab_size {
                bail!("token id {idx} >= vocab_size {}", self.vocab_size);
            }
            let row = &self.weights[idx * self.dim..(idx + 1) * self.dim];
            for (a, &w) in acc.iter_mut().zip(row) {
                *a += w as f64;
            }
            count += 1;
        }
        if count == 0 {
            return Ok(vec![0.0f32; self.dim]);
        }
        let inv = 1.0 / (count as f64);
        let mut sq = 0.0f64;
        for a in &mut acc {
            *a *= inv;
            sq += *a * *a;
        }
        let norm = sq.sqrt();
        if norm <= 1e-12 || !norm.is_finite() {
            return Ok(vec![0.0f32; self.dim]);
        }
        Ok(acc.into_iter().map(|a| (a / norm) as f32).collect())
    }

    fn encode_many_flat(&self, texts: &[String], threads: usize) -> Result<Vec<f32>> {
        let n = texts.len();
        let dim = self.dim;
        let mut out = vec![0.0f32; n * dim];
        if threads <= 1 || n < 64 {
            for (i, t) in texts.iter().enumerate() {
                let v = self.encode(t)?;
                out[i * dim..(i + 1) * dim].copy_from_slice(&v);
            }
            return Ok(out);
        }
        let workers = threads.min(n);
        let rows_per_worker = n.div_ceil(workers);
        let results: Vec<Result<()>> = std::thread::scope(|s| {
            let mut handles = Vec::with_capacity(workers);
            for (chunk_idx, out_chunk) in out.chunks_mut(rows_per_worker * dim).enumerate() {
                let start = chunk_idx * rows_per_worker;
                let end = (start + rows_per_worker).min(n);
                let slice = &texts[start..end];
                handles.push(s.spawn(move || {
                    for (local_i, t) in slice.iter().enumerate() {
                        let v = self.encode(t)?;
                        out_chunk[local_i * dim..(local_i + 1) * dim].copy_from_slice(&v);
                    }
                    Ok(())
                }));
            }
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });
        for r in results {
            r?;
        }
        Ok(out)
    }
}

// ---- Exact SHA-1 dev/heldout split matching bench/fetch.py::is_dev(qid) ----

fn sha1_first_u32(input: &[u8]) -> u32 {
    let mut h0: u32 = 0x6745_2301;
    let mut h1: u32 = 0xEFCD_AB89;
    let mut h2: u32 = 0x98BA_DCFE;
    let mut h3: u32 = 0x1032_5476;
    let mut h4: u32 = 0xC3D2_E1F0;

    let bit_len = (input.len() as u64) * 8;
    let mut msg = input.to_vec();
    msg.push(0x80);
    while (msg.len() % 64) != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A82_7999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9_EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1B_BCDC),
                _ => (b ^ c ^ d, 0xCA62_C1D6),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }
    h0
}

fn is_dev_qid(qid: &str) -> bool {
    (sha1_first_u32(qid.as_bytes()) % 10) < 3
}

fn clip_query(text: &str) -> String {
    if text.len() <= 500 {
        return text.to_owned();
    }
    let mut end = 500;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

// ---- Dataset loaders ----

struct CorpusDoc {
    doc_id: String,
    title: String,
    text: String,
}

struct Dataset {
    docs: Vec<CorpusDoc>,
    queries: Vec<(String, String)>,
    qrels: HashMap<String, HashMap<String, i32>>,
}

fn load_beir(dir: &Path, qrels_file: &str) -> Dataset {
    let mut docs = Vec::new();
    for line in fs::read_to_string(dir.join("corpus.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).unwrap();
        docs.push(CorpusDoc {
            doc_id: v["_id"].as_str().unwrap().to_owned(),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            text: v["text"].as_str().unwrap_or("").to_owned(),
        });
    }
    let mut all_q = HashMap::new();
    for line in fs::read_to_string(dir.join("queries.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).unwrap();
        all_q.insert(
            v["_id"].as_str().unwrap().to_owned(),
            v["text"].as_str().unwrap().to_owned(),
        );
    }
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for line in fs::read_to_string(dir.join("qrels").join(qrels_file))
        .unwrap()
        .lines()
    {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 || parts[0] == "query-id" {
            continue;
        }
        let rel: i32 = parts[2].parse().unwrap_or(0);
        qrels
            .entry(parts[0].to_owned())
            .or_default()
            .insert(parts[1].to_owned(), rel);
    }
    let mut queries: Vec<(String, String)> = all_q
        .into_iter()
        .filter(|(qid, _)| qrels.contains_key(qid))
        .collect();
    queries.sort_by(|a, b| a.0.cmp(&b.0));
    Dataset {
        docs,
        queries,
        qrels,
    }
}

fn load_alloprof(converted_dir: &Path) -> Dataset {
    let mut docs = Vec::new();
    for line in fs::read_to_string(converted_dir.join("corpus.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).unwrap();
        docs.push(CorpusDoc {
            doc_id: v["_id"].as_str().unwrap().to_owned(),
            title: v["title"].as_str().unwrap_or("").to_owned(),
            text: v["text"].as_str().unwrap_or("").to_owned(),
        });
    }
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for line in fs::read_to_string(converted_dir.join("qrels.tsv"))
        .unwrap()
        .lines()
    {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 {
            continue;
        }
        let rel: i32 = parts[2].parse().unwrap_or(0);
        qrels
            .entry(parts[0].to_owned())
            .or_default()
            .insert(parts[1].to_owned(), rel);
    }
    let mut queries = Vec::new();
    for line in fs::read_to_string(converted_dir.join("queries.jsonl"))
        .unwrap()
        .lines()
    {
        if line.trim().is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(line).unwrap();
        let id = v["_id"].as_str().unwrap().to_owned();
        if qrels.contains_key(&id) {
            queries.push((id, v["text"].as_str().unwrap().to_owned()));
        }
    }
    queries.sort_by(|a, b| a.0.cmp(&b.0));
    Dataset {
        docs,
        queries,
        qrels,
    }
}

fn load_syntec(dir: &Path) -> Dataset {
    let raw_docs: Vec<Value> =
        serde_json::from_str(&fs::read_to_string(dir.join("documents.json")).unwrap()).unwrap();
    let rows: Vec<Value> =
        serde_json::from_str(&fs::read_to_string(dir.join("queries.json")).unwrap()).unwrap();
    let docs = raw_docs
        .into_iter()
        .map(|d| CorpusDoc {
            doc_id: match &d["id"] {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            },
            title: d["title"].as_str().unwrap_or("").to_owned(),
            text: d["content"].as_str().unwrap_or("").to_owned(),
        })
        .collect();
    let mut queries = Vec::new();
    let mut qrels: HashMap<String, HashMap<String, i32>> = HashMap::new();
    for (i, r) in rows.into_iter().enumerate() {
        let qid = i.to_string();
        let q = r["Question"].as_str().unwrap().to_owned();
        let art = match &r["Article"] {
            Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        queries.push((qid.clone(), q));
        qrels.entry(qid).or_default().insert(art, 1);
    }
    Dataset {
        docs,
        queries,
        qrels,
    }
}

// ---- SQLite chunking + production Tantivy BM25 (`footnote_subword_v2`) ----

struct BuiltCorpus {
    _dir: tempfile::TempDir,
    db: Connection,
    chunk_ids: Vec<i64>,
    cid_to_doc: HashMap<i64, String>,
    chunk_texts: Vec<String>,
}

fn build_footnote_corpus(
    db_path: &Path,
    docs: &[CorpusDoc],
    dir: tempfile::TempDir,
) -> BuiltCorpus {
    let db = footnote_search::store::open(db_path, true).unwrap();
    let tx = db.unchecked_transaction().unwrap();
    for (i, doc) in docs.iter().enumerate() {
        let sid = (i + 1) as i64;
        let body = if doc.title.is_empty() {
            format!("{}\n", doc.text)
        } else {
            format!("# {}\n\n{}\n", doc.title, doc.text)
        };
        let sha = footnote_core::hash(body.as_bytes());
        tx.execute(
            "INSERT INTO sources(id,root,path,sha256,revision,status,extractor) VALUES(?1,'',?2,?3,1,'indexed','txt')",
            params![sid, format!("{}.txt", doc.doc_id), sha],
        )
        .unwrap();
        footnote_search::store::text_chunks(&tx, sid, &body, None).unwrap();
    }
    tx.commit().unwrap();
    footnote_search::lexical::sync(&db).unwrap();

    let mut chunk_ids = Vec::new();
    let mut cid_to_doc = HashMap::new();
    let mut chunk_texts = Vec::new();
    let mut s = db
        .prepare("SELECT c.id, s.path, c.heading, c.text FROM chunks c JOIN sources s ON s.id=c.source_id WHERE s.status='indexed' ORDER BY c.id")
        .unwrap();
    for row in s
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })
        .unwrap()
    {
        let (cid, path, heading, text) = row.unwrap();
        let doc_id = path.strip_suffix(".txt").unwrap_or(&path).to_owned();
        chunk_ids.push(cid);
        cid_to_doc.insert(cid, doc_id);
        let full = if heading.is_empty() {
            text
        } else {
            format!("{heading}\n{text}")
        };
        chunk_texts.push(full);
    }
    drop(s);

    BuiltCorpus {
        _dir: dir,
        db,
        chunk_ids,
        cid_to_doc,
        chunk_texts,
    }
}

// ---- Exact Footnote dense z-score + convex-combination fusion ----

fn dense_z_f32(chunk_vecs: &[f32], qvec: &[f32], dim: usize, n_chunks: usize) -> Vec<f64> {
    let mut cos = Vec::with_capacity(n_chunks);
    let mut sum = 0.0f64;
    for i in 0..n_chunks {
        let row = &chunk_vecs[i * dim..(i + 1) * dim];
        let mut dot = 0.0f32;
        for (&a, &b) in row.iter().zip(qvec) {
            dot += a * b;
        }
        let d = dot as f64;
        cos.push(d);
        sum += d;
    }
    let n = n_chunks.max(1) as f64;
    let mean = sum / n;
    let var = cos.iter().map(|c| (c - mean) * (c - mean)).sum::<f64>() / n;
    let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
    cos.into_iter().map(|c| (c - mean) / sd).collect()
}

fn fuse_exact(
    chunk_ids: &[i64],
    dense_z: &[f64],
    lex_hits: &[(i64, f64)],
    limit: usize,
) -> Vec<i64> {
    let mut den_idx: Vec<(usize, f64)> = dense_z.iter().copied().enumerate().collect();
    let cmp_idx = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1)
            .then(chunk_ids[a.0].cmp(&chunk_ids[b.0]))
    };
    if den_idx.len() > POOL {
        den_idx.select_nth_unstable_by(POOL, cmp_idx);
        den_idx.truncate(POOL);
    }
    den_idx.sort_by(cmp_idx);

    let mut lex_top: Vec<(i64, f64)> = lex_hits.iter().copied().filter(|(_, s)| *s > 0.0).collect();
    lex_top.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    lex_top.truncate(POOL);

    if lex_top.is_empty() {
        return den_idx
            .into_iter()
            .take(limit)
            .map(|(i, _)| chunk_ids[i])
            .collect();
    }

    let mut cand_ids: Vec<i64> = lex_hits
        .iter()
        .take(2 * POOL)
        .map(|(id, _)| *id)
        .chain(den_idx.iter().map(|(i, _)| chunk_ids[*i]))
        .collect();
    cand_ids.sort_unstable();
    cand_ids.dedup();

    let lex_map: HashMap<i64, f64> = lex_hits.iter().copied().collect();
    let mut lex_cands: Vec<(usize, f64)> = Vec::new();
    let mut den_cands: Vec<(usize, f64)> = Vec::new();
    for (ci, &cid) in cand_ids.iter().enumerate() {
        if let Some(&l) = lex_map.get(&cid)
            && l > 0.0
        {
            lex_cands.push((ci, l));
        }
        if let Ok(pos) = chunk_ids.binary_search(&cid) {
            den_cands.push((ci, dense_z[pos]));
        }
    }
    let cmp_cand = |a: &(usize, f64), b: &(usize, f64)| {
        b.1.total_cmp(&a.1).then(cand_ids[a.0].cmp(&cand_ids[b.0]))
    };
    lex_cands.sort_by(cmp_cand);
    den_cands.sort_by(cmp_cand);
    lex_cands.truncate(POOL);
    den_cands.truncate(POOL);

    let stats = |xs: &[(usize, f64)]| {
        let n = xs.len().max(1) as f64;
        let mean = xs.iter().map(|x| x.1).sum::<f64>() / n;
        let var = xs.iter().map(|x| (x.1 - mean) * (x.1 - mean)).sum::<f64>() / n;
        let sd = if var > 0.0 { var.sqrt() } else { 1.0 };
        (mean, sd)
    };
    let (mean_l, sd_l) = stats(&lex_cands);
    let (mean_d, sd_d) = stats(&den_cands);
    let floor_l = lex_cands
        .iter()
        .map(|(_, v)| (v - mean_l) / sd_l)
        .fold(f64::INFINITY, f64::min)
        - 1.0;
    let floor_d = den_cands
        .iter()
        .map(|(_, v)| (v - mean_d) / sd_d)
        .fold(f64::INFINITY, f64::min)
        - 1e-9;

    let mut slots = vec![(false, floor_d, floor_l); cand_ids.len()];
    for &(i, v) in &lex_cands {
        slots[i].0 = true;
        slots[i].2 = (v - mean_l) / sd_l;
    }
    for &(i, v) in &den_cands {
        slots[i].0 = true;
        slots[i].1 = (v - mean_d) / sd_d;
    }
    let mut out: Vec<(usize, f64)> = slots
        .iter()
        .enumerate()
        .filter_map(|(i, &(seen, d, l))| seen.then_some((i, ALPHA * d + (1.0 - ALPHA) * l)))
        .collect();
    out.sort_by(cmp_cand);
    out.into_iter()
        .take(limit)
        .map(|(i, _)| cand_ids[i])
        .collect()
}

// ---- Metrics + deterministic 10,000-resample paired bootstrap ----

fn dedupe_docs(cids: &[i64], cid_to_doc: &HashMap<i64, String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    let mut out = Vec::new();
    for cid in cids {
        if let Some(d) = cid_to_doc.get(cid)
            && seen.insert(d.as_str())
        {
            out.push(d.clone());
        }
    }
    out
}

fn ndcg_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    let mut dcg = 0.0;
    for (i, d) in ranked.iter().take(10).enumerate() {
        let rel = *qrel.get(d).unwrap_or(&0);
        if rel > 0 {
            dcg += (rel as f64) / ((i + 2) as f64).log2();
        }
    }
    let mut ideal: Vec<i32> = qrel.values().copied().filter(|&v| v > 0).collect();
    ideal.sort_unstable_by(|a, b| b.cmp(a));
    let mut idcg = 0.0;
    for (i, rel) in ideal.into_iter().take(10).enumerate() {
        idcg += (rel as f64) / ((i + 2) as f64).log2();
    }
    if idcg > 0.0 { dcg / idcg } else { 0.0 }
}

fn recall_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    let pos: BTreeSet<&str> = qrel
        .iter()
        .filter(|(_, v)| **v > 0)
        .map(|(k, _)| k.as_str())
        .collect();
    if pos.is_empty() {
        return 0.0;
    }
    let hits = ranked
        .iter()
        .take(10)
        .filter(|d| pos.contains(String::as_str(d)))
        .count();
    hits as f64 / pos.len() as f64
}

fn mrr_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    for (i, d) in ranked.iter().take(10).enumerate() {
        if *qrel.get(d).unwrap_or(&0) > 0 {
            return 1.0 / (i + 1) as f64;
        }
    }
    0.0
}

fn paired_bootstrap_ci(base: &[f64], cand: &[f64]) -> (f64, f64, f64, usize, usize) {
    assert_eq!(base.len(), cand.len());
    let n = base.len();
    let diffs: Vec<f64> = base.iter().zip(cand).map(|(a, b)| b - a).collect();
    let mean = diffs.iter().sum::<f64>() / n.max(1) as f64;
    let wins = diffs.iter().filter(|&&d| d > 1e-12).count();
    let losses = diffs.iter().filter(|&&d| d < -1e-12).count();

    let mut state: u64 = 2026_1126;
    let mut next_u64 = || {
        state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };
    const RESAMPLES: usize = 10_000;
    let mut means = Vec::with_capacity(RESAMPLES);
    let nf = n.max(1) as f64;
    for _ in 0..RESAMPLES {
        let mut s = 0.0;
        for _ in 0..n {
            let idx = (next_u64() as usize) % n;
            s += diffs[idx];
        }
        means.push(s / nf);
    }
    means.sort_by(|a, b| a.total_cmp(b));
    (mean, means[250], means[9750], wins, losses)
}

fn rankings_sha256(rankings: &[Vec<String>]) -> String {
    let mut buf = Vec::new();
    for r in rankings {
        for d in r {
            buf.extend_from_slice(d.as_bytes());
            buf.push(b',');
        }
        buf.push(b'\n');
    }
    footnote_core::hash(&buf)
}

fn process_memory_mib() -> Option<(f64, f64)> {
    #[cfg(windows)]
    {
        let pid = std::process::id();
        let out = std::process::Command::new("powershell")
            .args([
                "-NoProfile",
                "-Command",
                &format!(
                    "$p = Get-Process -Id {pid}; \"$([math]::Round($p.WorkingSet64/1MB, 2)),$([math]::Round($p.PeakWorkingSet64/1MB, 2))\""
                ),
            ])
            .output()
            .ok()?;
        let s = String::from_utf8_lossy(&out.stdout);
        let (ws, peak) = s.trim().split_once(',')?;
        Some((ws.parse().ok()?, peak.parse().ok()?))
    }
    #[cfg(not(windows))]
    {
        None
    }
}

fn eval_corpus(name: &str, ds: &Dataset, models: &[&StaticModel], report_heldout: bool) {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join(format!("{name}.db"));
    let t_build = Instant::now();
    let corpus = build_footnote_corpus(&db_path, &ds.docs, dir);
    let n_chunks = corpus.chunk_ids.len();
    eprintln!(
        "\n================================================================================\n\
         CORPUS: {} (docs={}, chunks={}, test_queries={}, chunk+tantivy={:.2}s)\n\
         ================================================================================",
        name,
        ds.docs.len(),
        n_chunks,
        ds.queries.len(),
        t_build.elapsed().as_secs_f64()
    );

    // 1. Shipped Tantivy BM25 (`footnote_subword_v2`, OR, top 1000)
    let mut lex_hits_all = Vec::with_capacity(ds.queries.len());
    let mut bm25_rankings = Vec::with_capacity(ds.queries.len());
    for (_, qtext) in &ds.queries {
        let cq = clip_query(qtext);
        let hits: Vec<(i64, f64)> =
            footnote_search::lexical::top_hits(&corpus.db, &cq, LEX_SHORTLIST)
                .unwrap()
                .unwrap()
                .into_iter()
                .map(|(id, s)| (id, s as f64))
                .collect();
        let lex_cids: Vec<i64> = hits.iter().take(60).map(|(id, _)| *id).collect();
        bm25_rankings.push(dedupe_docs(&lex_cids, &corpus.cid_to_doc));
        lex_hits_all.push(hits);
    }

    let bm25_ndcgs: Vec<f64> = ds
        .queries
        .iter()
        .zip(&bm25_rankings)
        .map(|((qid, _), r)| ndcg_at_10(r, &ds.qrels[qid]))
        .collect();
    let bm25_rec10 = ds
        .queries
        .iter()
        .zip(&bm25_rankings)
        .map(|((qid, _), r)| recall_at_10(r, &ds.qrels[qid]))
        .sum::<f64>()
        / ds.queries.len() as f64;
    let bm25_mrr10 = ds
        .queries
        .iter()
        .zip(&bm25_rankings)
        .map(|((qid, _), r)| mrr_at_10(r, &ds.qrels[qid]))
        .sum::<f64>()
        / ds.queries.len() as f64;
    let bm25_mean = bm25_ndcgs.iter().sum::<f64>() / bm25_ndcgs.len() as f64;
    eprintln!(
        "  BASELINE bm25 (footnote_subword_v2): nDCG@10={:.4}  R@10={:.4}  MRR@10={:.4}",
        bm25_mean, bm25_rec10, bm25_mrr10
    );
    if report_heldout {
        let held_bm25: Vec<f64> = ds
            .queries
            .iter()
            .zip(&bm25_ndcgs)
            .filter(|((qid, _), _)| !is_dev_qid(qid))
            .map(|(_, &v)| v)
            .collect();
        eprintln!(
            "    [HELDOUT n={}] bm25 nDCG@10={:.4}",
            held_bm25.len(),
            held_bm25.iter().sum::<f64>() / held_bm25.len() as f64
        );
    }

    let clipped_queries: Vec<String> = ds.queries.iter().map(|(_, q)| clip_query(q)).collect();

    for m in models {
        let t_chunks_12 = Instant::now();
        let chunk_vecs = m.encode_many_flat(&corpus.chunk_texts, 12).unwrap();
        let chunks_sec_12 = t_chunks_12.elapsed().as_secs_f64();
        let chunks_per_s = n_chunks as f64 / chunks_sec_12.max(1e-9);

        let q_vecs = m.encode_many_flat(&clipped_queries, 1).unwrap();

        // Score all queries (dense z-scores computed in parallel over immutable slices)
        let dim = m.dim;
        let all_dense_z: Vec<Vec<f64>> = std::thread::scope(|s| {
            let workers = 12usize.min(ds.queries.len()).max(1);
            let per = ds.queries.len().div_ceil(workers);
            let handles: Vec<_> = (0..workers)
                .map(|w| {
                    let start = w * per;
                    let end = (start + per).min(ds.queries.len());
                    let cv = &chunk_vecs;
                    let qv = &q_vecs;
                    s.spawn(move || {
                        (start..end)
                            .map(|qi| dense_z_f32(cv, &qv[qi * dim..(qi + 1) * dim], dim, n_chunks))
                            .collect::<Vec<_>>()
                    })
                })
                .collect();
            handles
                .into_iter()
                .flat_map(|h| h.join().unwrap())
                .collect()
        });

        let mut den_rankings = Vec::with_capacity(ds.queries.len());
        let mut hyb_rankings = Vec::with_capacity(ds.queries.len());
        for qi in 0..ds.queries.len() {
            let dz = &all_dense_z[qi];
            let mut idx_top: Vec<(usize, f64)> = dz.iter().copied().enumerate().collect();
            let cmp = |a: &(usize, f64), b: &(usize, f64)| {
                b.1.total_cmp(&a.1)
                    .then(corpus.chunk_ids[a.0].cmp(&corpus.chunk_ids[b.0]))
            };
            if idx_top.len() > 60 {
                idx_top.select_nth_unstable_by(60, cmp);
                idx_top.truncate(60);
            }
            idx_top.sort_by(cmp);
            let den_cids: Vec<i64> = idx_top
                .into_iter()
                .map(|(i, _)| corpus.chunk_ids[i])
                .collect();
            den_rankings.push(dedupe_docs(&den_cids, &corpus.cid_to_doc));

            let hyb_cids = fuse_exact(&corpus.chunk_ids, dz, &lex_hits_all[qi], 20);
            hyb_rankings.push(dedupe_docs(&hyb_cids, &corpus.cid_to_doc));
        }

        // Two-pass determinism check on first min(200, Q) queries
        let det_n = ds.queries.len().min(200);
        let q_vecs_p2 = m.encode_many_flat(&clipped_queries[..det_n], 1).unwrap();
        let mut hyb_pass2 = Vec::with_capacity(det_n);
        for qi in 0..det_n {
            let dz2 = dense_z_f32(
                &chunk_vecs,
                &q_vecs_p2[qi * dim..(qi + 1) * dim],
                dim,
                n_chunks,
            );
            let hyb_cids2 = fuse_exact(&corpus.chunk_ids, &dz2, &lex_hits_all[qi], 20);
            hyb_pass2.push(dedupe_docs(&hyb_cids2, &corpus.cid_to_doc));
        }
        assert_eq!(
            rankings_sha256(&hyb_rankings[..det_n]),
            rankings_sha256(&hyb_pass2),
            "non-deterministic rankings for {}",
            m.name
        );

        let den_ndcgs: Vec<f64> = ds
            .queries
            .iter()
            .zip(&den_rankings)
            .map(|((qid, _), r)| ndcg_at_10(r, &ds.qrels[qid]))
            .collect();
        let hyb_ndcgs: Vec<f64> = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| ndcg_at_10(r, &ds.qrels[qid]))
            .collect();
        let den_rec10 = ds
            .queries
            .iter()
            .zip(&den_rankings)
            .map(|((qid, _), r)| recall_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;
        let hyb_rec10 = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| recall_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;
        let hyb_mrr10 = ds
            .queries
            .iter()
            .zip(&hyb_rankings)
            .map(|((qid, _), r)| mrr_at_10(r, &ds.qrels[qid]))
            .sum::<f64>()
            / ds.queries.len() as f64;

        let den_mean = den_ndcgs.iter().sum::<f64>() / den_ndcgs.len() as f64;
        let hyb_mean = hyb_ndcgs.iter().sum::<f64>() / hyb_ndcgs.len() as f64;
        let (dd, dlo, dhi, dw, dl) = paired_bootstrap_ci(&bm25_ndcgs, &den_ndcgs);
        let (hd, hlo, hhi, hw, hl) = paired_bootstrap_ci(&bm25_ndcgs, &hyb_ndcgs);

        eprintln!(
            "  {} (d={}, {:.1} chunks/s @12t | det=OK):",
            m.name, dim, chunks_per_s
        );
        eprintln!(
            "    DENSE:  nDCG@10={:.4} (R@10={:.4}) | Δ_bm25={:+.4} 95%CI=[{:+.4}, {:+.4}] W/L={}/{}",
            den_mean, den_rec10, dd, dlo, dhi, dw, dl
        );
        eprintln!(
            "    HYBRID: nDCG@10={:.4} (R@10={:.4} MRR@10={:.4}) | Δ_bm25={:+.4} 95%CI=[{:+.4}, {:+.4}] W/L={}/{}",
            hyb_mean, hyb_rec10, hyb_mrr10, hd, hlo, hhi, hw, hl
        );

        if report_heldout {
            let held_idx: Vec<usize> = ds
                .queries
                .iter()
                .enumerate()
                .filter(|(_, (qid, _))| !is_dev_qid(qid))
                .map(|(i, _)| i)
                .collect();
            let b_h: Vec<f64> = held_idx.iter().map(|&i| bm25_ndcgs[i]).collect();
            let d_h: Vec<f64> = held_idx.iter().map(|&i| den_ndcgs[i]).collect();
            let h_h: Vec<f64> = held_idx.iter().map(|&i| hyb_ndcgs[i]).collect();
            let (hdd, hdlo, hdhi, _, _) = paired_bootstrap_ci(&b_h, &d_h);
            let (hhd, hhlo, hhhi, _, _) = paired_bootstrap_ci(&b_h, &h_h);
            eprintln!(
                "    [HELDOUT n={}] DENSE={:.4} ({:+.4} [{:+.4},{:+.4}]) | HYBRID={:.4} ({:+.4} [{:+.4},{:+.4}])",
                held_idx.len(),
                d_h.iter().sum::<f64>() / d_h.len() as f64,
                hdd,
                hdlo,
                hdhi,
                h_h.iter().sum::<f64>() / h_h.len() as f64,
                hhd,
                hhlo,
                hhhi,
            );
        }
    }
}

fn bench_throughput(
    models: &[&StaticModel],
    ort_dirs: &[PathBuf],
    passages: &[String],
    queries: &[String],
) {
    eprintln!(
        "\n================================================================================\n\
         THROUGHPUT & LATENCY ({} real passages, {} queries)\n\
         ================================================================================",
        passages.len(),
        queries.len()
    );
    for m in models {
        // Warmup
        let _ = m
            .encode_many_flat(&passages[..32.min(passages.len())], 1)
            .unwrap();

        let t1 = Instant::now();
        let _ = m.encode_many_flat(passages, 1).unwrap();
        let s1 = t1.elapsed().as_secs_f64();

        let t12 = Instant::now();
        let _ = m.encode_many_flat(passages, 12).unwrap();
        let s12 = t12.elapsed().as_secs_f64();

        for q in queries.iter().take(20) {
            let _ = m.encode(q).unwrap();
        }
        let mut q_us = Vec::with_capacity(queries.len());
        for q in queries {
            let tq = Instant::now();
            let _ = m.encode(q).unwrap();
            q_us.push(tq.elapsed().as_secs_f64() * 1_000_000.0);
        }
        q_us.sort_by(|a, b| a.total_cmp(b));
        let p50 = q_us[q_us.len() / 2];
        let p95 = q_us[(q_us.len() * 95) / 100];
        let mean = q_us.iter().sum::<f64>() / q_us.len() as f64;
        let disk_mb = (m.safetensors_bytes + m.tokenizer_bytes) as f64 / (1024.0 * 1024.0);
        eprintln!(
            "  {:<26} disk={:>6.2} MiB | 1t={:>8.0} ch/s ({:.3}s) | 12t={:>9.0} ch/s ({:.3}s) | query p50={:>5.1} us p95={:>5.1} us mean={:>5.1} us",
            m.name,
            disk_mb,
            passages.len() as f64 / s1.max(1e-9),
            s1,
            passages.len() as f64 / s12.max(1e-9),
            s12,
            p50,
            p95,
            mean
        );
    }

    if !ort_dirs.is_empty() {
        let mut total_bulk_s = 0.0f64;
        let mut q_p50s = Vec::new();
        let ort_passages = &passages[..passages.len().min(400)];
        let ort_queries = &queries[..queries.len().min(60)];
        for dir in ort_dirs {
            let mut enc = footnote_search::encoder::Encoder::load(dir).unwrap();
            let _ = enc
                .encode(&ort_passages[..8.min(ort_passages.len())], "passage")
                .unwrap();
            let tb = Instant::now();
            let _ = enc.encode(ort_passages, "passage").unwrap();
            let sb = tb.elapsed().as_secs_f64();
            // Scale proportionally if passages > ort_passages
            let scaled_s = sb * (passages.len() as f64 / ort_passages.len() as f64);
            total_bulk_s += scaled_s;

            for q in ort_queries.iter().take(5) {
                let _ = enc.encode(std::slice::from_ref(q), "query").unwrap();
            }
            let mut qt_ms = Vec::with_capacity(ort_queries.len());
            for q in ort_queries {
                let tq = Instant::now();
                let _ = enc.encode(std::slice::from_ref(q), "query").unwrap();
                qt_ms.push(tq.elapsed().as_secs_f64() * 1000.0);
            }
            qt_ms.sort_by(|a, b| a.total_cmp(b));
            let p50 = qt_ms[qt_ms.len() / 2];
            let p95 = qt_ms[(qt_ms.len() * 95) / 100];
            q_p50s.push(p50);
            eprintln!(
                "  ORT {:<22} bulk({}t)={:>6.1} ch/s (est {:.1}s / {}p) | query p50={:.2} ms p95={:.2} ms",
                dir.file_name().unwrap().to_string_lossy(),
                footnote_search::encoder::bulk_threads(),
                ort_passages.len() as f64 / sb.max(1e-9),
                scaled_s,
                passages.len(),
                p50,
                p95
            );
        }
        eprintln!(
            "  ORT SHIPPED PAIR ({} models) COMBINED: {:.1} ch/s ({:.1}s / {}p), query p50 sum={:.2} ms",
            ort_dirs.len(),
            passages.len() as f64 / total_bulk_s.max(1e-9),
            total_bulk_s,
            passages.len(),
            q_p50s.iter().sum::<f64>()
        );
    }
}

fn synthetic_safetensors(vocab: &[[f32; 4]]) -> Vec<u8> {
    let shape = [vocab.len(), 4];
    let byte_len = vocab.len() * 4 * 4;
    let header = serde_json::json!({
        "embeddings": {
            "dtype": "F32",
            "shape": shape,
            "data_offsets": [0, byte_len],
        }
    })
    .to_string();
    let hb = header.as_bytes();
    let mut out = Vec::with_capacity(8 + hb.len() + byte_len);
    out.extend_from_slice(&(hb.len() as u64).to_le_bytes());
    out.extend_from_slice(hb);
    for row in vocab {
        for &x in row {
            out.extend_from_slice(&x.to_le_bytes());
        }
    }
    out
}

fn synthetic_wordpiece_tokenizer_json() -> String {
    serde_json::json!({
        "version": "1.0",
        "truncation": null,
        "padding": null,
        "added_tokens": [
            {"id": 0, "content": "[PAD]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true},
            {"id": 1, "content": "[UNK]", "single_word": false, "lstrip": false, "rstrip": false, "normalized": false, "special": true}
        ],
        "normalizer": {"type": "Lowercase"},
        "pre_tokenizer": {"type": "WhitespaceSplit"},
        "post_processor": null,
        "decoder": null,
        "model": {
            "type": "WordPiece",
            "unk_token": "[UNK]",
            "continuing_subword_prefix": "##",
            "max_input_chars_per_word": 100,
            "vocab": {
                "[PAD]": 0,
                "[UNK]": 1,
                "alpha": 2,
                "beta": 3
            }
        }
    })
    .to_string()
}

#[test]
fn safetensors_parser_and_static_model_encode_match_reference_math() {
    let tmp = tempfile::tempdir().unwrap();
    let st = synthetic_safetensors(&[
        [99.0, 99.0, 99.0, 99.0], // [PAD] = 0
        [50.0, 50.0, 50.0, 50.0], // [UNK] = 1 (must be ignored!)
        [3.0, 0.0, 0.0, 0.0],     // "alpha" = 2
        [0.0, 4.0, 0.0, 0.0],     // "beta" = 3
    ]);
    fs::write(tmp.path().join("model.safetensors"), &st).unwrap();
    fs::write(
        tmp.path().join("tokenizer.json"),
        synthetic_wordpiece_tokenizer_json(),
    )
    .unwrap();

    let model = StaticModel::load(tmp.path()).unwrap();
    assert_eq!(
        (model.vocab_size, model.dim, model.unk_token_id),
        (4, 4, Some(1))
    );

    // "alpha oovtoken beta" -> [2, 1 (filtered), 3] -> mean = [1.5, 2.0, 0, 0] -> L2 = [0.6, 0.8, 0, 0]
    let v = model.encode("alpha oovtoken beta").unwrap();
    assert!((v[0] - 0.6).abs() < 1e-6, "got {v:?}");
    assert!((v[1] - 0.8).abs() < 1e-6, "got {v:?}");
    assert!(v[2].abs() < 1e-6 && v[3].abs() < 1e-6);

    // OOV-only text -> zero vector
    let zero = model.encode("oovonly").unwrap();
    assert_eq!(zero, vec![0.0, 0.0, 0.0, 0.0]);

    // Empty text -> zero vector
    let empty = model.encode("").unwrap();
    assert_eq!(empty, vec![0.0, 0.0, 0.0, 0.0]);
}

#[test]
fn malformed_safetensors_headers_are_rejected() {
    assert!(parse_safetensors_f32(&[1, 2, 3]).is_err());
    let mut bad_len = vec![0xffu8; 16];
    bad_len[..8].copy_from_slice(&1000u64.to_le_bytes());
    assert!(parse_safetensors_f32(&bad_len).is_err());
}

#[test]
#[ignore]
fn bench_model2vec_mem_probe_52() {
    if !env_enabled() {
        return;
    }
    let dir = std::env::var_os("FOOTNOTE_M2V_MODEL_DIR")
        .map(PathBuf::from)
        .expect("set FOOTNOTE_M2V_MODEL_DIR");
    let before = process_memory_mib();
    let t0 = Instant::now();
    let model = StaticModel::load(&dir).unwrap();
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let mut acc = 0.0f32;
    for i in 0..100 {
        let v = model
            .encode(&format!(
                "probe query sentence number {i} testing vocabulary lookup"
            ))
            .unwrap();
        acc += v[0];
    }
    let after = process_memory_mib();
    eprintln!(
        "MEM_PROBE {}: vocab={} dim={} load={:.1}ms disk={:.2}MiB before={:?} after={:?} chk={:.3}",
        model.name,
        model.vocab_size,
        model.dim,
        load_ms,
        (model.safetensors_bytes + model.tokenizer_bytes) as f64 / (1024.0 * 1024.0),
        before,
        after,
        acc
    );
}

#[test]
#[ignore]
fn bench_model2vec_52() {
    if !env_enabled() {
        eprintln!("skipping bench_model2vec_52 (set FOOTNOTE_RUN_BENCHES=1 to run)");
        return;
    }
    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();
    let data_root = std::env::var_os("FOOTNOTE_BENCH_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| repo_root.join("bench/.cache"));
    let allo_dir = std::env::var_os("FOOTNOTE_ALLOPROF_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| data_root.join("alloprof/converted"));
    let m2v_root = std::env::var_os("FOOTNOTE_M2V_MODELS_DIR")
        .map(PathBuf::from)
        .expect("set FOOTNOTE_M2V_MODELS_DIR");

    let model_names = [
        "potion-base-2M",
        "potion-base-8M",
        "potion-base-32M",
        "potion-multilingual-128M",
    ];
    let loaded: Vec<StaticModel> = model_names
        .iter()
        .map(|name| StaticModel::load(&m2v_root.join(name)).unwrap())
        .collect();
    for m in &loaded {
        eprintln!(
            "LOADED {} | vocab={} dim={} unk={:?} safetensors={:.2} MiB tok={:.2} MiB",
            m.name,
            m.vocab_size,
            m.dim,
            m.unk_token_id,
            m.safetensors_bytes as f64 / (1024.0 * 1024.0),
            m.tokenizer_bytes as f64 / (1024.0 * 1024.0),
        );
    }
    let refs: Vec<&StaticModel> = loaded.iter().collect();

    let scifact = load_beir(&data_root.join("scifact"), "test.tsv");
    let nfcorpus = load_beir(&data_root.join("nfcorpus"), "test.tsv");
    let syntec = load_syntec(&data_root.join("syntec"));
    let alloprof = load_alloprof(&allo_dir);

    assert_eq!(scifact.queries.len(), 300, "unexpected SciFact query count");
    assert_eq!(
        nfcorpus.queries.len(),
        323,
        "unexpected NFCorpus query count"
    );
    assert_eq!(syntec.queries.len(), 100, "unexpected Syntec query count");
    assert_eq!(
        alloprof.queries.len(),
        2316,
        "unexpected Alloprof query count"
    );

    // 1. Indexing throughput & single-query latency (including ONNX pair comparison when present)
    let pass_dir = tempfile::tempdir().unwrap();
    let pass_db = pass_dir.path().join("scifact_thru.db");
    let pass_corpus = build_footnote_corpus(&pass_db, &scifact.docs, pass_dir);
    let ort_dirs: Vec<PathBuf> = std::env::var_os("FOOTNOTE_ORT_MODELS_DIR")
        .map(PathBuf::from)
        .map(|root| {
            ["bekko-a8m", "gte-small"]
                .into_iter()
                .map(|n| root.join(n))
                .filter(|p| p.join("manifest.json").is_file())
                .collect()
        })
        .unwrap_or_default();
    let sample_queries: Vec<String> = scifact
        .queries
        .iter()
        .take(200)
        .map(|(_, q)| clip_query(q))
        .collect();
    bench_throughput(&refs, &ort_dirs, &pass_corpus.chunk_texts, &sample_queries);
    drop(pass_corpus);

    // 2. Retrieval evaluation on all 4 datasets
    eval_corpus("scifact", &scifact, &refs, false);
    eval_corpus("nfcorpus", &nfcorpus, &refs, false);
    eval_corpus("syntec", &syntec, &refs, false);
    eval_corpus("alloprof", &alloprof, &refs, true);
}
