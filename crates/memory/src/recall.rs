//! Recall: activation scoring and associative (PPR) neighbours.

use super::{
    Connection, HYDRATE_CHUNK, HashMap, HashSet, MEMORY_SCOPE, MemoryMeta, OptionalExtension,
    PUBLIC_MEMORY, PathBuf, Result, ToSql, Value, anchors_for_ids, candidates, in_placeholders,
    json, metadata_for_ids, normalize_scope, origins_for_ids, records, semantic, tag, tags_for_ids,
};

/// Weights for the unified activation score in [`recall_with_config`] (#667, #668).
#[derive(Clone, Copy, Debug)]
pub struct ActivationConfig {
    pub w_tag: f64,
    pub w_session: f64,
    pub w_fact: f64,
    pub w_locked: f64,
    pub w_error_fix: f64,
    pub alpha: f64,
}

impl ActivationConfig {
    pub const DEFAULT: Self = Self {
        w_tag: 0.35,
        w_session: 0.15,
        w_fact: 0.10,
        w_locked: 0.25,
        w_error_fix: 0.20,
        alpha: 0.35,
    };
}

pub(crate) fn parse_days(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if !s.is_ascii() || b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: i64 = s[5..7].parse().ok()?;
    let d: i64 = s[8..10].parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn query_tokens(query: &str) -> std::collections::HashSet<String> {
    query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn tag_matches_query(tag: &str, q_tok: &std::collections::HashSet<String>) -> bool {
    q_tok.contains(tag)
        || (tag.contains('-')
            && tag
                .split('-')
                .all(|part| !part.is_empty() && q_tok.contains(part)))
}

fn soft_tag_boost(tags: &[String], q_tok: &HashSet<String>, w_tag: f64) -> f64 {
    if w_tag == 0.0 || q_tok.is_empty() {
        return 0.0;
    }
    let non_meta: Vec<&str> = tags
        .iter()
        .map(String::as_str)
        .filter(|t| !crate::metadata::is_meta_tag(t))
        .collect();
    if non_meta.is_empty() {
        return 0.0;
    }
    let overlap = non_meta
        .iter()
        .filter(|t| tag_matches_query(t, q_tok))
        .count();
    let denom = non_meta.len().clamp(1, 3) as f64;
    w_tag * (overlap as f64) / denom
}

fn temporal_decay(
    kind: &str,
    observed_at: &str,
    tags: &[String],
    t_ref_days: Option<i64>,
    cfg: &ActivationConfig,
) -> f64 {
    if kind == "preference" || kind == "fix" || tags.iter().any(|t| t == "locked") {
        return 0.0;
    }
    let (Some(ref_d), Some(obs_d)) = (t_ref_days, parse_days(observed_at)) else {
        return 0.0;
    };
    let dt = (ref_d - obs_d).max(0) as f64;
    match kind {
        "session" => -cfg.w_session * (1.0 - (-dt / 14.0).exp()),
        "fact" => -cfg.w_fact * (1.0 - (-dt / 90.0).exp()),
        _ => 0.0,
    }
}

fn has_diagnostic_signature(query: &str) -> bool {
    if query.contains("error[") || query.contains("FAILED") {
        return true;
    }
    let lower = query.to_ascii_lowercase();
    lower.contains("panic") || lower.contains("stack backtrace")
}

fn kind_and_locked_prior(
    kind: &str,
    tags: &[String],
    has_diag: bool,
    cfg: &ActivationConfig,
) -> f64 {
    let locked = if tags.iter().any(|t| t == "locked") {
        cfg.w_locked
    } else {
        0.0
    };
    let fix = if kind == "fix" && has_diag {
        cfg.w_error_fix
    } else {
        0.0
    };
    locked + fix
}

/// Memories relevant to a prompt: global ones plus the current project's (and, with `tags`, those sharing a tag or untagged),
/// best first. The scope and tags narrow the candidates before ranking, so other projects never push a memory out of the top.
pub fn recall(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    limit: usize,
    models: &[PathBuf],
    tags: &[String],
) -> Result<Value> {
    recall_with_config(
        c,
        query,
        project,
        limit,
        models,
        tags,
        ActivationConfig::DEFAULT,
    )
}

const ASSOC_SEEDS: usize = 4;
const ASSOC_ANCHOR_WEIGHT: f64 = 1.0;
const ASSOC_SESSION_WEIGHT: f64 = 0.4;
const ASSOC_SESSION_MAX_DF: usize = 8;

struct SeedInfo {
    id: i64,
    score: f64,
}

struct NeighborRow {
    kind: String,
    scope: String,
    observed_at: String,
    text: String,
}

/// Batch-load text and display metadata only for non-direct 1-hop neighbors (#668).
fn neighbors_for_ids(c: &Connection, ids: &[i64]) -> Result<HashMap<i64, NeighborRow>> {
    let mut out: HashMap<i64, NeighborRow> = HashMap::new();
    if ids.is_empty() {
        return Ok(out);
    }
    for chunk in ids.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let sql = format!(
            "SELECT c.id, m.kind, {MEMORY_SCOPE}, m.observed_at, c.text
             FROM memories m
             JOIN sources s ON s.id=m.source_id
             JOIN chunks c ON c.source_id=s.id
             WHERE c.id IN ({ph}) AND s.status='indexed' AND {PUBLIC_MEMORY}"
        );
        let mut s = c.prepare_cached(&sql)?;
        let params: Vec<&dyn ToSql> = chunk.iter().map(|id| id as &dyn ToSql).collect();
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                NeighborRow {
                    kind: r.get(1)?,
                    scope: r.get(2)?,
                    observed_at: r.get(3)?,
                    text: r.get(4)?,
                },
            ))
        })?;
        for row in rows {
            let (id, nr) = row?;
            out.insert(id, nr);
        }
    }
    Ok(out)
}

fn query_feature_ids(
    c: &Connection,
    sql_template: &str,
    features: &[String],
    project: &str,
) -> Result<std::collections::BTreeMap<String, Vec<i64>>> {
    let mut by_feature: std::collections::BTreeMap<String, Vec<i64>> =
        std::collections::BTreeMap::new();
    for chunk in features.chunks(HYDRATE_CHUNK) {
        let ph = in_placeholders(1, chunk.len());
        let proj_idx = chunk.len() + 1;
        let sql = sql_template
            .replace("{PH}", &ph)
            .replace("{PROJ}", &format!("?{proj_idx}"));
        let mut s = c.prepare_cached(&sql)?;
        let mut params: Vec<&dyn ToSql> = chunk.iter().map(|f| f as &dyn ToSql).collect();
        let proj_owned = project.to_string();
        params.push(&proj_owned);
        let rows = s.query_map(params.as_slice(), |r| {
            Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (id, feat) = row?;
            let list = by_feature.entry(feat).or_default();
            if list.last() != Some(&id) {
                list.push(id);
            }
        }
    }
    Ok(by_feature)
}

fn spread_feature(
    by_feature: std::collections::BTreeMap<String, Vec<i64>>,
    seeds_for_feature: &HashMap<String, Vec<(i64, f64)>>,
    only: &HashSet<i64>,
    weight_for_df: impl Fn(usize) -> f64,
    assoc: &mut HashMap<i64, f64>,
) {
    for (feat, ids) in by_feature {
        let df = ids.len();
        if df < 2 {
            continue;
        }
        let w = weight_for_df(df);
        if w <= 0.0 {
            continue;
        }
        let step = w / (df as f64);
        let Some(feat_seeds) = seeds_for_feature.get(&feat) else {
            continue;
        };
        for &(seed_id, seed_score) in feat_seeds {
            for &id in &ids {
                if id != seed_id && only.contains(&id) {
                    *assoc.entry(id).or_insert(0.0) += seed_score * step;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn associative_neighbors(
    c: &Connection,
    project: &str,
    only: &HashSet<i64>,
    pool: usize,
    tags_empty: bool,
    seeds: &[SeedInfo],
    tags_map: &HashMap<i64, Vec<String>>,
    meta_map: &HashMap<i64, MemoryMeta>,
    alpha: f64,
) -> Result<HashMap<i64, f64>> {
    if alpha <= 0.0 || seeds.is_empty() {
        return Ok(HashMap::new());
    }
    let seed_ids: Vec<i64> = seeds.iter().map(|s| s.id).collect();
    let anchors_map = anchors_for_ids(c, &seed_ids)?;

    let mut anchor_seeds: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
    let mut tag_seeds: HashMap<String, Vec<(i64, f64)>> = HashMap::new();
    let mut session_seeds: HashMap<String, Vec<(i64, f64)>> = HashMap::new();

    for s in seeds {
        if let Some(anchors) = anchors_map.get(&s.id) {
            for a in anchors {
                anchor_seeds
                    .entry(a.clone())
                    .or_default()
                    .push((s.id, s.score));
            }
        }
        if let Some(tags) = tags_map.get(&s.id) {
            for t in tags {
                if !crate::metadata::is_meta_tag(t) {
                    tag_seeds
                        .entry(t.clone())
                        .or_default()
                        .push((s.id, s.score));
                }
            }
        }
        if let Some(meta) = meta_map.get(&s.id)
            && let Some(sess) = meta
                .session
                .as_deref()
                .map(str::trim)
                .filter(|v| !v.is_empty())
        {
            session_seeds
                .entry(sess.to_string())
                .or_default()
                .push((s.id, s.score));
        }
    }

    if anchor_seeds.is_empty() && tag_seeds.is_empty() && session_seeds.is_empty() {
        return Ok(HashMap::new());
    }

    let mut assoc: HashMap<i64, f64> = HashMap::new();

    if !anchor_seeds.is_empty() {
        let mut features: Vec<String> = anchor_seeds.keys().cloned().collect();
        features.sort_unstable();
        let sql = format!(
            "SELECT DISTINCT c.id, a.anchor
             FROM memory_anchors a
             JOIN memories m ON m.source_id=a.source_id
             JOIN sources s ON s.id=m.source_id
             JOIN chunks c ON c.source_id=s.id
             WHERE a.anchor IN ({{PH}}) AND s.status='indexed' AND {PUBLIC_MEMORY}
               AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}={{PROJ}})
             ORDER BY c.id"
        );
        let by_feat = query_feature_ids(c, &sql, &features, project)?;
        spread_feature(
            by_feat,
            &anchor_seeds,
            only,
            |_| ASSOC_ANCHOR_WEIGHT,
            &mut assoc,
        );
    }

    if !tag_seeds.is_empty() {
        let n_mem: i64 = if tags_empty {
            pool as i64
        } else {
            c.prepare_cached(&format!(
                "SELECT count(*) FROM memories m JOIN sources s ON s.id=m.source_id
                 WHERE s.status='indexed' AND {PUBLIC_MEMORY}
                   AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}=?1)"
            ))?
            .query_row([project], |r| r.get(0))?
        };
        let mut features: Vec<String> = tag_seeds.keys().cloned().collect();
        features.sort_unstable();
        let sql = format!(
            "SELECT DISTINCT c.id, t.tag
             FROM memory_tags t
             JOIN memories m ON m.source_id=t.source_id
             JOIN sources s ON s.id=m.source_id
             JOIN chunks c ON c.source_id=s.id
             WHERE t.tag IN ({{PH}}) AND s.status='indexed' AND {PUBLIC_MEMORY}
               AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}={{PROJ}})
             ORDER BY c.id"
        );
        let by_feat = query_feature_ids(c, &sql, &features, project)?;
        spread_feature(
            by_feat,
            &tag_seeds,
            only,
            |df| {
                if n_mem <= 1 {
                    0.0
                } else {
                    ((n_mem as f64) / (1.0 + df as f64)).ln().max(0.0) / (1.0 + n_mem as f64).ln()
                }
            },
            &mut assoc,
        );
    }

    if !session_seeds.is_empty() {
        let mut features: Vec<String> = session_seeds.keys().cloned().collect();
        features.sort_unstable();
        let sql = format!(
            "SELECT DISTINCT c.id, m.session
             FROM memories m
             JOIN sources s ON s.id=m.source_id
             JOIN chunks c ON c.source_id=s.id
             WHERE m.session IN ({{PH}}) AND s.status='indexed' AND {PUBLIC_MEMORY}
               AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}={{PROJ}})
             ORDER BY c.id"
        );
        let by_feat = query_feature_ids(c, &sql, &features, project)?;
        spread_feature(
            by_feat,
            &session_seeds,
            only,
            |df| {
                if df <= ASSOC_SESSION_MAX_DF {
                    ASSOC_SESSION_WEIGHT
                } else {
                    0.0
                }
            },
            &mut assoc,
        );
    }

    for v in assoc.values_mut() {
        *v *= alpha;
    }
    Ok(assoc)
}

/// Like [`recall`], with explicit [`ActivationConfig`] weights for ablation and tuning (#667, #668).
pub fn recall_with_config(
    c: &Connection,
    query: &str,
    project: Option<&str>,
    limit: usize,
    models: &[PathBuf],
    tags: &[String],
    cfg: ActivationConfig,
) -> Result<Value> {
    for t in tags {
        tag(t)?;
    }
    let project = normalize_scope(project.unwrap_or(""));
    let only = candidates(c, Some(&project), tags)?;
    let pool = only.len();
    let filters = records::Filters {
        only: Some(only.clone()),
        ..Default::default()
    };
    // Ask for the maximum; the scope check below stays as a guard.
    let found = if models.is_empty() {
        footnote_search::store::search(c, query, 20, &filters)?
    } else {
        semantic::search(c, query, 20, &filters, models)?
    };
    let t_ref: Option<String> = c
        .prepare_cached(&format!(
            "SELECT max(m.observed_at) FROM memories m JOIN sources s ON s.id=m.source_id
             WHERE s.status='indexed' AND {PUBLIC_MEMORY}
               AND ({MEMORY_SCOPE}='global' OR {MEMORY_SCOPE}=?1)"
        ))?
        .query_row([&project], |r| r.get(0))
        .optional()?
        .flatten();
    let t_ref_days = t_ref.as_deref().and_then(parse_days);
    let q_tok = query_tokens(query);
    let has_diag = has_diagnostic_signature(query);
    let is_hybrid = found["mode"] != "lexical" && !models.is_empty();

    let raw_hits: Vec<(usize, i64, &Value)> = found["results"]
        .as_array()
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(rank_idx, hit)| hit["id"].as_i64().map(|id| (rank_idx, id, hit)))
        .collect();
    let hit_ids: Vec<i64> = raw_hits.iter().map(|(_, id, _)| *id).collect();
    let meta_map = metadata_for_ids(c, &hit_ids)?;
    let tags_map = tags_for_ids(c, &hit_ids)?;
    let origins_map = origins_for_ids(c, &hit_ids)?;

    struct DirectHit {
        id: i64,
        rank_idx: usize,
        init_score: f64,
        has_fusion: bool,
        entry: Value,
    }

    let mut direct: Vec<DirectHit> = Vec::with_capacity(raw_hits.len());
    let mut direct_ids: HashSet<i64> = HashSet::with_capacity(raw_hits.len());
    for (rank_idx, id, hit) in raw_hits {
        let Some(meta) = meta_map.get(&id) else {
            continue;
        };
        if meta.scope != "global" && meta.scope != project {
            continue;
        }
        let mem_tags = tags_map.get(&id).cloned().unwrap_or_default();
        let fusion_opt = hit.get("fusion_score").and_then(Value::as_f64);
        let base_score = fusion_opt.unwrap_or(1.0 - (rank_idx as f64) * 0.02);
        let delta_tag = soft_tag_boost(&mem_tags, &q_tok, cfg.w_tag);
        let delta_time = temporal_decay(&meta.kind, &meta.observed_at, &mem_tags, t_ref_days, &cfg);
        let delta_prior = kind_and_locked_prior(&meta.kind, &mem_tags, has_diag, &cfg);
        let init_score = base_score + delta_tag + delta_time + delta_prior;
        let _ = meta.supersedes;
        let mut entry = json!({
            "id": id,
            "kind": meta.kind,
            "scope": meta.scope,
            "observed_at": meta.observed_at,
            "tags": mem_tags,
            "origin": origins_map.get(&id).cloned(),
            "text": hit["text"],
            "score": if fusion_opt.is_some() { json!(init_score) } else { Value::Null },
        });
        if let Some(cos) = hit.get("dense_cosine") {
            entry["dense_cosine"] = cos.clone();
        }
        direct_ids.insert(id);
        direct.push(DirectHit {
            id,
            rank_idx,
            init_score,
            has_fusion: fusion_opt.is_some(),
            entry,
        });
    }

    let mut seed_candidates: Vec<SeedInfo> = direct
        .iter()
        .filter(|d| d.init_score > 0.0)
        .map(|d| SeedInfo {
            id: d.id,
            score: d.init_score,
        })
        .collect();
    seed_candidates.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| b.id.cmp(&a.id)));
    seed_candidates.truncate(ASSOC_SEEDS);

    let assoc_map = associative_neighbors(
        c,
        &project,
        &only,
        pool,
        tags.is_empty(),
        &seed_candidates,
        &tags_map,
        &meta_map,
        cfg.alpha,
    )?;

    let mut new_ids: Vec<i64> = assoc_map
        .iter()
        .filter(|(id, score)| !direct_ids.contains(id) && **score > 0.0)
        .map(|(id, _)| *id)
        .collect();
    new_ids.sort_unstable();

    let mut scored: Vec<(f64, usize, Value)> = Vec::with_capacity(direct.len() + new_ids.len());
    for mut d in direct {
        let assoc = assoc_map.get(&d.id).copied().unwrap_or(0.0);
        let activation = d.init_score + assoc;
        if d.has_fusion {
            d.entry["score"] = json!(activation);
        }
        scored.push((activation, d.rank_idx, d.entry));
    }

    if !new_ids.is_empty() {
        let neighbor_rows = neighbors_for_ids(c, &new_ids)?;
        let new_tags = tags_for_ids(c, &new_ids)?;
        let new_origins = origins_for_ids(c, &new_ids)?;
        for id in new_ids {
            let Some(nr) = neighbor_rows.get(&id) else {
                continue;
            };
            let mem_tags = new_tags.get(&id).cloned().unwrap_or_default();
            let assoc = assoc_map[&id];
            let delta_tag = soft_tag_boost(&mem_tags, &q_tok, cfg.w_tag);
            let delta_time = temporal_decay(&nr.kind, &nr.observed_at, &mem_tags, t_ref_days, &cfg);
            let delta_prior = kind_and_locked_prior(&nr.kind, &mem_tags, has_diag, &cfg);
            let activation = assoc + delta_tag + delta_time + delta_prior;
            let score_val = if is_hybrid {
                json!(activation)
            } else {
                Value::Null
            };
            let entry = json!({
                "id": id,
                "kind": nr.kind,
                "scope": nr.scope,
                "observed_at": nr.observed_at,
                "tags": mem_tags,
                "origin": new_origins.get(&id).cloned(),
                "text": nr.text,
                "score": score_val,
            });
            scored.push((activation, usize::MAX, entry));
        }
    }

    scored.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| b.2["id"].as_i64().cmp(&a.2["id"].as_i64()))
    });
    let out: Vec<Value> = scored
        .into_iter()
        .take(limit)
        .map(|(_, _, entry)| entry)
        .collect();
    // shortcut: no relevance threshold yet, the top `limit` are returned; calibrate one on held-out data before auto-injection ships.
    Ok(
        json!({"kind": "memory_recall", "mode": found["mode"], "tags_used": tags, "candidates": pool, "memories": out}),
    )
}
