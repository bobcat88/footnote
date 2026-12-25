//! Helpers that model2vec_bench.rs and bilingual_stemming_bench.rs both score with.

use std::collections::{BTreeSet, HashMap};

// ---- Exact SHA-1 dev/heldout split matching bench/fetch.py::is_dev(qid) ----

pub(super) fn sha1_first_u32(input: &[u8]) -> u32 {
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

pub(super) fn is_dev_qid(qid: &str) -> bool {
    (sha1_first_u32(qid.as_bytes()) % 10) < 3
}

// ---- Ranked-list metrics ----

pub(super) fn dedupe_docs(cids: &[i64], cid_to_doc: &HashMap<i64, String>) -> Vec<String> {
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

pub(super) fn ndcg_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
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

pub(super) fn recall_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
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

pub(super) fn mrr_at_10(ranked: &[String], qrel: &HashMap<String, i32>) -> f64 {
    for (i, d) in ranked.iter().take(10).enumerate() {
        if *qrel.get(d).unwrap_or(&0) > 0 {
            return 1.0 / (i + 1) as f64;
        }
    }
    0.0
}
