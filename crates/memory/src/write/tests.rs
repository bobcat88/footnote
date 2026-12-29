// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

#![allow(clippy::unwrap_used, clippy::expect_used)]

mod near_duplicate_tests {
    use super::super::*;
    use crate::test_alloc::count_allocs;

    /// The check as it was before #476: every existing memory tokenized up front, candidate vectors rebuilt per memory.
    fn reference_is_near_duplicate(a: &str, b: &str) -> bool {
        let tok_a = norm_tokens(a);
        let tok_b = norm_tokens(b);
        if tok_a.is_empty() || tok_b.is_empty() {
            return false;
        }
        if tok_a == tok_b {
            return true;
        }
        let nums = |t: &[String]| -> Vec<String> {
            t.iter()
                .filter(|w| w.bytes().any(|b| b.is_ascii_digit()))
                .cloned()
                .collect()
        };
        let content = |t: &[String]| -> Vec<String> {
            t.iter()
                .filter(|w| !is_stopword_for_dedup(w))
                .cloned()
                .collect()
        };
        if nums(&tok_a) != nums(&tok_b) {
            return false;
        }
        let (content_a, content_b) = (content(&tok_a), content(&tok_b));
        if content_a.len() < 3 || content_b.len() < 3 {
            return false;
        }
        if extract_text_anchors(a) != extract_text_anchors(b) {
            return false;
        }
        if content_a == content_b {
            return true;
        }
        if content_a.len() == content_b.len() && content_a.len() >= 4 {
            let diffs: Vec<_> = content_a
                .iter()
                .zip(&content_b)
                .filter(|(x, y)| x != y)
                .collect();
            if let [(wa, wb)] = diffs[..] {
                return !is_protected_diff_word(wa)
                    && !is_protected_diff_word(wb)
                    && shares_inflection_stem(wa, wb);
            }
        }
        false
    }

    fn candidate(id: i64, text: &str) -> DedupCandidate {
        DedupCandidate {
            source_id: id,
            chunk_id: id,
            text: text.to_owned(),
            tokens: None,
            anchors: None,
        }
    }

    fn check(a: &str, b: &str) -> bool {
        let tokens = norm_tokens(a);
        let mut probe = DedupProbe::new(a, &tokens);
        is_near_duplicate(&mut probe, &mut candidate(1, b))
    }

    #[test]
    fn near_duplicate_prefilter_matches_reference() {
        let texts = [
            "Always run `cargo test --locked` before commit.",
            "always run cargo test --locked before commit!",
            "Always run `cargo test --locked` before committing.",
            "Always run cargo test before committing.",
            "Staging database port is 5433 for orchard.",
            "Staging database port is 5434 for orchard.",
            "The staging database port is 5433 for the orchard.",
            "ÉCOLE Straße naïve café stores data.",
            "école strasse naïve café storing data.",
            "École Straße naïve café storing data.",
            "re\u{301}sume build",
            "resume build",
            "Prompt recall skips duplicate IDs already delivered in the pack.",
            "Prompt recall skip duplicate IDs already delivered in the pack.",
            "Never enable the cache.",
            "Always enable the cache.",
            "the of a an",
            "The of a an",
            "",
            "!!!",
            "A",
            "word",
            "Word.",
        ];
        for a in texts {
            for b in texts {
                assert_eq!(
                    check(a, b),
                    reference_is_near_duplicate(a, b),
                    "{a:?} vs {b:?}"
                );
            }
        }
    }

    #[test]
    fn near_duplicate_allocations_drop_for_unrelated_scope() {
        // 2,000 unrelated memories of about 60 lowercase words each, as a scope cache loaded from the database.
        let mut seed: u64 = 0x5eed;
        let mut word = || {
            let mut w = String::new();
            for _ in 0..7 {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                w.push(char::from(b'a' + (seed >> 59) as u8 % 26));
            }
            w
        };
        let existing: Vec<DedupCandidate> = (0..2000)
            .map(|i| {
                let text = (0..60).map(|_| word()).collect::<Vec<_>>().join(" ");
                candidate(i, &text)
            })
            .collect();
        let saved = "Prompt recall skips duplicate identifiers already delivered in the pack.";

        let (old_hit, old_allocs) = count_allocs(|| {
            existing
                .iter()
                .any(|e| reference_is_near_duplicate(saved, &e.text))
        });
        let db = Connection::open_in_memory().unwrap();
        let mut cache = HashMap::new();
        cache.insert(("alpha".to_owned(), "fact".to_owned()), existing);
        let (new_hit, new_allocs) = count_allocs(|| {
            near_duplicate_existing(&db, "alpha", "fact", saved, &mut cache).unwrap()
        });
        assert!(!old_hit && new_hit.is_none());
        eprintln!(
            "#476 near-duplicate check, 2000 unrelated memories: before {old_allocs} allocations, after {new_allocs}"
        );
        assert!(
            old_allocs > 100_000,
            "reference must tokenize every memory: {old_allocs}"
        );
        assert!(
            new_allocs < 100,
            "the prefilter must skip tokenizing unrelated memories: {new_allocs}"
        );
        assert!(cache.values().flatten().all(|e| e.tokens.is_none()));
    }
}

mod meta_tag_guard_tests {
    use super::super::*;

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();
        (dir, c)
    }

    #[test]
    fn mcp_remember_rejects_disallowed_meta_tags() {
        let (_dir, mut c) = test_db();
        for tag in ["locked", "project-context", "guarded", "binding", "handoff"] {
            let item = json!([{
                "kind": "fact",
                "scope": "proj",
                "text": format!("attempting meta tag {tag} on a fact"),
                "observed_at": "2026-01-01",
                "tags": [tag]
            }]);
            let res = remember_in_context(&mut c, &item, &[], "mcp", Some("proj"), None);
            assert!(
                res.is_err(),
                "origin=mcp must reject META_TAG `{tag}` on kind=fact, got {res:?}"
            );
        }
    }

    #[test]
    fn mcp_remember_preserves_session_handoff_and_pending_preference_binding() {
        let (_dir, mut c) = test_db();
        let handoff = json!([{
            "kind": "session",
            "scope": "proj",
            "text": "session handoff summary for next turn",
            "observed_at": "2026-01-01",
            "tags": ["handoff"]
        }]);
        let res =
            remember_in_context(&mut c, &handoff, &[], "mcp", Some("proj"), Some("wt")).unwrap();
        let handoff_id = res["stored"][0]["id"].as_i64().unwrap();
        let handoff_status: String = c
            .query_row(
                "SELECT s.status FROM chunks ch JOIN sources s ON s.id = ch.source_id WHERE ch.id = ?1",
                [handoff_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(handoff_status, "indexed");

        let pref = json!([{
            "kind": "preference",
            "scope": "proj",
            "text": "always run targeted tests before full gate",
            "observed_at": "2026-01-01",
            "tags": ["binding"]
        }]);
        let res = remember_in_context(&mut c, &pref, &[], "mcp", Some("proj"), None).unwrap();
        let pref_id = res["stored"][0]["id"].as_i64().unwrap();
        let pref_status: String = c
            .query_row(
                "SELECT s.status FROM chunks ch JOIN sources s ON s.id = ch.source_id WHERE ch.id = ?1",
                [pref_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pref_status, "pending");
    }

    #[test]
    fn mcp_placeholder_scope_routes_to_current_project_or_refuses_unbound() {
        let (_dir, mut c) = test_db();
        for (i, placeholder) in ["repo", "REPO", "project", "<project>", "<repo>"]
            .iter()
            .enumerate()
        {
            let item = json!([{
                "kind": "fact",
                "scope": placeholder,
                "text": format!("placeholder scope test entry {i} for ultrazip"),
                "observed_at": "2026-12-21"
            }]);
            let res =
                remember_in_context(&mut c, &item, &[], "mcp", Some("ultrazip"), None).unwrap();
            assert_eq!(res["routed"], 1, "placeholder={placeholder}");
            assert_eq!(res["stored"][0]["scope"], "ultrazip");
            assert_eq!(
                res["stored"][0]["routed_from"],
                placeholder.to_ascii_lowercase()
            );
            assert!(
                res["stored"][0]["routed_reason"]
                    .as_str()
                    .is_some_and(|r| r.contains("ultrazip")),
                "missing routed_reason: {res}"
            );
            let chunk_id = res["stored"][0]["id"].as_i64().unwrap();
            let db_scope: String = c
                .query_row(
                    "SELECT m.scope FROM chunks ch JOIN memories m ON m.source_id = ch.source_id WHERE ch.id = ?1",
                    [chunk_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(db_scope, "ultrazip");
        }

        // Unbound MCP session must refuse placeholder scopes and name the real scope values.
        for placeholder in ["repo", "project", "<project>"] {
            let item = json!([{
                "kind": "fact",
                "scope": placeholder,
                "text": format!("unbound placeholder {placeholder}"),
                "observed_at": "2026-12-21"
            }]);
            let err = remember_in_context(&mut c, &item, &[], "mcp", None, None).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("global") && msg.contains("personal"),
                "expected scope guidance for {placeholder}, got: {msg}"
            );
        }

        // If the current project is literally named `repo`, keep it without routing.
        let literal_repo = json!([{
            "kind": "fact",
            "scope": "repo",
            "text": "literal project named repo stores directly",
            "observed_at": "2026-12-21"
        }]);
        let res =
            remember_in_context(&mut c, &literal_repo, &[], "mcp", Some("repo"), None).unwrap();
        assert!(res.get("routed").is_none());
        assert_eq!(res["stored"][0]["scope"], "repo");
        assert!(res["stored"][0].get("routed_from").is_none());

        // Unbound CLI callers keep literal `repo` working for fixtures whose directory is named `repo`.
        let cli_repo = json!([{
            "kind": "fact",
            "scope": "repo",
            "text": "cli fixture in a directory named repo",
            "observed_at": "2026-12-21"
        }]);
        let res = remember_in_context(&mut c, &cli_repo, &[], "cli", None, None).unwrap();
        assert_eq!(res["stored"][0]["scope"], "repo");
    }

    #[test]
    fn remember_accepts_rfc3339_observed_at_and_explains_format_on_invalid() {
        let (_dir, mut c) = test_db();
        for (i, raw) in [
            "2026-12-21T14:30:00Z",
            "2026-12-21T23:59:59.123456+02:00",
            "2026-12-21t08:00:00z",
            "2026-12-21 08:00:00-05:00",
        ]
        .iter()
        .enumerate()
        {
            let item = json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": format!("rfc3339 observed_at case {i} with distinct payload"),
                "observed_at": raw
            }]);
            let res = remember_in_context(&mut c, &item, &[], "mcp", Some("alpha"), None).unwrap();
            let chunk_id = res["stored"][0]["id"].as_i64().unwrap();
            let stored_date: String = c
                .query_row(
                    "SELECT m.observed_at FROM chunks ch JOIN memories m ON m.source_id = ch.source_id WHERE ch.id = ?1",
                    [chunk_id],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(stored_date, "2026-12-21", "raw={raw}");
        }

        for bad in [
            "2026-12-21T25:00:00Z",
            "2026-12-21T14:30:00",
            "2026-12-21notadatetime",
            "2026-02-30T10:00:00Z",
            "2026-12-21T14:30:00+25:00",
            "2026-12-21T14:30:00.Z",
            "2026-12-21T14:30:00Z-extra",
        ] {
            let item = json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": format!("invalid observed_at {bad}"),
                "observed_at": bad
            }]);
            let err =
                remember_in_context(&mut c, &item, &[], "mcp", Some("alpha"), None).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains("YYYY-MM-DD"),
                "expected YYYY-MM-DD format error for {bad}, got: {msg}"
            );
        }
    }

    #[test]
    fn mcp_handoff_receipt_emits_recall_warning_only_for_mcp_handoffs() {
        let (_dir, mut c) = test_db();
        let mcp_handoff = json!([{
            "kind": "session",
            "scope": "proj",
            "text": "mcp handoff state for next turn",
            "observed_at": "2026-12-21",
            "tags": ["handoff"]
        }]);
        let res = remember_in_context(&mut c, &mcp_handoff, &[], "mcp", Some("proj"), Some("wt"))
            .unwrap();
        assert_eq!(
            res["stored"][0]["recall_warning"],
            "Handoffs are excluded from recall. Save durable conclusions as facts."
        );

        let cli_handoff = json!([{
            "kind": "session",
            "scope": "proj",
            "text": "cli handoff state for next turn",
            "observed_at": "2026-12-21",
            "tags": ["handoff"]
        }]);
        let res = remember_in_context(&mut c, &cli_handoff, &[], "cli", Some("proj"), Some("wt"))
            .unwrap();
        assert!(res["stored"][0].get("recall_warning").is_none());

        let plain_session = json!([{
            "kind": "session",
            "scope": "proj",
            "text": "plain session note without handoff tag",
            "observed_at": "2026-12-21"
        }]);
        let res = remember_in_context(&mut c, &plain_session, &[], "mcp", Some("proj"), Some("wt"))
            .unwrap();
        assert!(res["stored"][0].get("recall_warning").is_none());
    }

    #[test]
    fn mcp_supersede_outside_the_bound_project_hides_the_target() {
        let (_dir, mut c) = test_db();
        let legacy = json!([{
            "kind": "fact",
            "scope": "repo",
            "text": "Legacy note previously saved under literal scope repo.",
            "observed_at": "2026-12-20"
        }]);
        let saved = remember_in_context(&mut c, &legacy, &[], "cli", None, None).unwrap();
        let legacy_id = saved["stored"][0]["id"].as_i64().unwrap();

        for attempted_scope in ["alpha", "repo"] {
            let item = json!([{
                "kind": "fact",
                "scope": attempted_scope,
                "text": format!("Corrected note attempting scope {attempted_scope}."),
                "observed_at": "2026-12-21",
                "supersedes": legacy_id
            }]);
            let err =
                remember_in_context(&mut c, &item, &[], "mcp", Some("alpha"), None).unwrap_err();
            let msg = format!("{err:#}");
            assert!(
                msg.contains(&format!("no agent memory with id {legacy_id}")),
                "attempted={attempted_scope}: {msg}"
            );
            assert!(
                !msg.contains("`repo`"),
                "scope disclosed (attempted={attempted_scope}): {msg}"
            );
        }

        let unbound = json!([{
            "kind": "fact",
            "scope": "repo",
            "text": "Unbound mcp save with placeholder scope.",
            "observed_at": "2026-12-21"
        }]);
        let err = remember_in_context(&mut c, &unbound, &[], "mcp", None, None).unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("footnote memory-rescope"),
            "expected memory-rescope guidance on unbound placeholder error, got: {msg}"
        );
    }

    #[test]
    fn nfd_diacritics_match_dedup_fts_query() {
        let (_dir, mut c) = test_db();
        let first = json!([{
            "kind": "fact",
            "scope": "alpha",
            "text": "Use Re\u{0301}sume\u{0301}Parser for UTF8 text data in core",
            "observed_at": "2026-12-01",
        }]);
        let r1 = remember(&mut c, &first, &[], "cli").unwrap();
        assert_eq!(r1["stored"].as_array().unwrap().len(), 1);

        let second = json!([{
            "kind": "fact",
            "scope": "alpha",
            "text": "Use Re\u{0301}sume\u{0301}Parser for UTF8 text data on core",
            "observed_at": "2026-12-01",
        }]);
        let r2 = remember(&mut c, &second, &[], "mcp").unwrap();
        assert_eq!(
            r2["duplicates"].as_u64().unwrap(),
            1,
            "NFD near-duplicate should match FTS5 unicode61: {r2:?}"
        );
    }

    #[test]
    fn same_batch_supersession_removes_old_from_active_sources() {
        let (_dir, mut c) = test_db();
        let saved = remember(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "old fact to supersede", "observed_at": "2026-12-01"}]),
            &[],
            "cli",
        )
        .unwrap();
        let old_chunk = saved["stored"][0]["id"].as_i64().unwrap();
        let old_src: i64 = c
            .query_row(
                "SELECT source_id FROM chunks WHERE id=?1",
                [old_chunk],
                |r| r.get(0),
            )
            .unwrap();

        let tx = c.transaction().unwrap();
        let mut state = SaveBatch::new(&tx, "cli", None);
        state.active_sources.insert(old_src, old_chunk);
        state.active_saved.push((0, old_chunk, "alpha".to_string()));
        state
            .save(
                &tx,
                RememberItem {
                    text: std::borrow::Cow::Borrowed("new fact superseding old"),
                    kind: "fact",
                    scope: "alpha".to_string(),
                    routed_from: None,
                    observed: "2026-12-02",
                    session: None,
                    tags: vec![],
                    anchors: vec![],
                    supersedes: Some((old_src, old_chunk)),
                    supersedes_guarded: false,
                    secrets_redacted: 0,
                    raw_sensitive_reason: None,
                },
            )
            .unwrap();
        assert!(
            !state.active_sources.contains_key(&old_src),
            "superseded source must be removed from active_sources"
        );
        assert!(
            state
                .active_saved
                .iter()
                .all(|(_, cid, _)| *cid != old_chunk),
            "superseded chunk must be removed from active_saved"
        );
    }
}

mod async_embed_tests {
    use super::super::*;
    use std::path::Path;
    use std::time::{Duration, Instant};

    fn test_db() -> (tempfile::TempDir, Connection) {
        let dir = tempfile::tempdir().unwrap();
        let c = footnote_search::store::open(&dir.path().join("memory.db"), true).unwrap();
        (dir, c)
    }

    fn write_dummy_model(dir: &Path, tag: &str) -> (PathBuf, String) {
        let model_dir = dir.join(format!("model-{tag}"));
        std::fs::create_dir_all(&model_dir).unwrap();
        let manifest = format!(r#"{{"runtime":"onnx","name":"dummy-{tag}"}}"#);
        std::fs::write(model_dir.join("manifest.json"), manifest.as_bytes()).unwrap();
        std::fs::write(model_dir.join("model.onnx"), b"stub").unwrap();
        std::fs::write(model_dir.join("tokenizer.json"), b"{}").unwrap();
        let (sha, _) = semantic::identity(&model_dir).unwrap();
        (model_dir, sha)
    }

    fn has_queue_table(c: &Connection) -> bool {
        has_table(c, ASYNC_EMBED_QUEUE_TABLE).unwrap()
    }

    fn unit_with_cosine(cos: f64) -> Vec<f64> {
        let mut v = vec![0.0; 384];
        v[0] = cos;
        v[1] = (1.0 - cos * cos).max(0.0).sqrt();
        v
    }

    fn ortho_vec(axis: usize) -> Vec<f64> {
        let mut v = vec![0.0; 384];
        v[axis] = 1.0;
        v
    }

    fn seed_chunk_vector(c: &Connection, model: &str, chunk_id: i64, vec: &[f64]) {
        c.execute(
            "INSERT OR IGNORE INTO embedding_models VALUES(?1,'{}','h',?2)",
            params![model, vec.len() as i64],
        )
        .unwrap();
        let (heading, text): (String, String) = c
            .query_row(
                "SELECT heading, text FROM chunks WHERE id=?1",
                [chunk_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        let sig = semantic::chunk_vector_signature(&heading, &text);
        let blob = semantic::quantize_vector(vec);
        c.execute(
            "INSERT OR REPLACE INTO embeddings VALUES(?1,'chunk',?2,?3,?4)",
            params![model, chunk_id, sig, blob],
        )
        .unwrap();
    }

    fn source_of(c: &Connection, chunk_id: i64) -> i64 {
        c.query_row(
            "SELECT source_id FROM chunks WHERE id=?1",
            [chunk_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn status_of(c: &Connection, chunk_id: i64) -> String {
        c.query_row(
            "SELECT s.status FROM chunks ch JOIN sources s ON s.id = ch.source_id WHERE ch.id=?1",
            [chunk_id],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn recurrence_rows(c: &Connection) -> Vec<(i64, String, String)> {
        if !has_table(c, "memory_recurrences").unwrap() {
            return Vec::new();
        }
        let mut stmt = c
            .prepare(
                "SELECT source_id, session_id, signal
                 FROM memory_recurrences
                 ORDER BY source_id ASC, session_id ASC, signal ASC",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn save_one(
        c: &mut Connection,
        text: &str,
        kind: &str,
        scope: &str,
        observed: &str,
        session: Option<&str>,
    ) -> i64 {
        let mut item = json!({
            "text": text,
            "kind": kind,
            "scope": scope,
            "observed_at": observed,
        });
        if let Some(s) = session {
            item["session"] = json!(s);
        }
        let r = remember(c, &json!([item]), &[], "cli").unwrap();
        r["stored"][0]["id"].as_i64().unwrap()
    }

    fn latency_stats_ms(samples: &[f64]) -> Value {
        let mut sorted = samples.to_vec();
        sorted.sort_by(f64::total_cmp);
        let n = sorted.len();
        if n == 0 {
            return json!({"count": 0});
        }
        let pct = |p: f64| -> f64 {
            let idx = ((n - 1) as f64 * p).round() as usize;
            let v = sorted[idx.min(n - 1)];
            (v * 1000.0).round() / 1000.0
        };
        let mean = sorted.iter().sum::<f64>() / (n as f64);
        let round3 = |v: f64| (v * 1000.0).round() / 1000.0;
        json!({
            "count": n,
            "min_ms": round3(sorted[0]),
            "mean_ms": round3(mean),
            "p50_ms": pct(0.50),
            "p95_ms": pct(0.95),
            "p99_ms": pct(0.99),
            "max_ms": round3(sorted[n - 1]),
        })
    }

    fn lexical_finds(c: &Connection, query: &str, chunk_id: i64) -> bool {
        let hits = lexical::top_ids(c, query, 10).unwrap().unwrap_or_default();
        hits.contains(&chunk_id)
    }

    #[test]
    fn remember_tail_is_immediately_visible_to_another_connection() {
        let (dir, mut writer) = test_db();
        let first = remember(&mut writer, &json!([{"kind":"fact", "scope":"alpha", "text":"First lighthouse fact.", "observed_at":"2026-12-20"}]), &[], "cli").unwrap();
        assert_eq!(first["lexical_index"], "ready");
        let second = remember(&mut writer, &json!([{"kind":"fact", "scope":"alpha", "text":"Second quartzunique fact.", "observed_at":"2026-12-20"}]), &[], "cli").unwrap();
        assert_eq!(second["lexical_index"], "ready");
        let id = second["stored"][0]["id"].as_i64().unwrap();
        let reader = footnote_search::store::open(&dir.path().join("memory.db"), false).unwrap();
        assert!(lexical_finds(&reader, "quartzunique", id));
    }

    #[test]
    fn default_sync_mode_never_creates_queue_table() {
        let (_dir, mut c) = test_db();
        assert!(!has_queue_table(&c));

        let r = remember(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Sync default stays clean.", "observed_at": "2026-12-20"}]),
            &[],
            "cli",
        )
        .unwrap();
        assert_eq!(r["stored"].as_array().unwrap().len(), 1);
        assert!(r.get("embeddings").is_none());
        assert!(!has_queue_table(&c));

        assert!(pending_embedding_chunks(&c, "m1").unwrap().is_empty());
        assert_eq!(
            async_embed_queue_counts(&c).unwrap(),
            AsyncEmbedQueueCounts::default()
        );
        assert!(!has_queue_table(&c));
    }

    #[test]
    fn durable_save_survives_queue_and_embed_errors() {
        let (dir, mut c) = test_db();

        // 1. Invalid/missing model path during opt-in async save.
        let missing_model = dir.path().join("does-not-exist-model");
        let r1 = remember_with_embed_mode(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Durable fact survives missing model path zephyr735a.", "observed_at": "2026-12-20"}]),
            std::slice::from_ref(&missing_model),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let id1 = r1["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(r1["lexical_index"], "ready");
        assert_eq!(r1["embeddings"]["mode"], "async");
        assert_eq!(r1["embeddings"]["status"], "enqueue_failed");
        assert_eq!(status_of(&c, id1), "indexed");
        assert!(lexical_finds(&c, "zephyr735a", id1));

        // 2. Failing SQLite trigger simulating a queue write error.
        let (model_dir, model_sha) = write_dummy_model(dir.path(), "trigger");
        ensure_async_embed_queue(&c).unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_async_queue_insert
             BEFORE INSERT ON async_embed_queue
             BEGIN
                 SELECT RAISE(ABORT, 'simulated queue disk full');
             END;",
        )
        .unwrap();
        let r2 = remember_with_embed_mode(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Durable fact survives queue insert trigger quartz735b.", "observed_at": "2026-12-20"}]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let id2 = r2["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(r2["lexical_index"], "ready");
        assert_eq!(r2["embeddings"]["mode"], "async");
        assert_eq!(r2["embeddings"]["status"], "enqueue_failed");
        assert!(
            r2["embeddings"]["error"]
                .as_str()
                .unwrap()
                .contains("simulated queue disk full")
        );
        assert_eq!(status_of(&c, id2), "indexed");
        assert!(lexical_finds(&c, "quartz735b", id2));

        // 3. Embedder failure during drain leaves committed memory intact.
        c.execute_batch("DROP TRIGGER fail_async_queue_insert;")
            .unwrap();
        let r3 = remember_with_embed_mode(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Durable fact survives embedder failure cobalt735c.", "observed_at": "2026-12-20"}]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let id3 = r3["stored"][0]["id"].as_i64().unwrap();
        let drain = drain_async_embed_queue(
            &mut c,
            AsyncEmbedConfig {
                max_attempts: 2,
                base_backoff_secs: 2,
                max_backoff_secs: 10,
                ..AsyncEmbedConfig::default()
            },
            1000,
            |_conn, _cid, _mid| Err(anyhow::anyhow!("encoder unavailable")),
        )
        .unwrap();
        assert_eq!(drain.retried, 1);
        assert_eq!(status_of(&c, id3), "indexed");
        assert!(lexical_finds(&c, "cobalt735c", id3));
        assert_eq!(pending_embedding_chunks(&c, &model_sha).unwrap(), vec![id3]);
    }

    #[test]
    fn immediate_lexical_read_after_write_and_pending_visibility() {
        let (dir, mut c) = test_db();
        let (model_dir, model_sha) = write_dummy_model(dir.path(), "vis");

        let saved = remember_with_embed_mode(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Immediate lexical read-after-write token amber735raw.",
                "observed_at": "2026-12-20"
            }]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let cid = saved["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(saved["lexical_index"], "ready");
        assert_eq!(saved["embeddings"]["mode"], "async");
        assert_eq!(saved["embeddings"]["status"], "pending");
        assert_eq!(saved["embeddings"]["queued_chunk_ids"], json!([cid]));
        assert_eq!(saved["embeddings"]["enqueued_jobs"], 1);
        assert_eq!(saved["embeddings"]["pending_count"], 1);

        // Lexical search succeeds immediately BEFORE draining embeddings.
        assert!(lexical_finds(&c, "amber735raw", cid));
        assert_eq!(pending_embedding_chunks(&c, &model_sha).unwrap(), vec![cid]);

        // In-progress job remains visible as pending until completed.
        c.execute(
            "UPDATE async_embed_queue SET status='in_progress', started_at=100 WHERE chunk_id=?1",
            [cid],
        )
        .unwrap();
        assert_eq!(pending_embedding_chunks(&c, &model_sha).unwrap(), vec![cid]);

        // Return to pending and drain cleanly.
        c.execute(
            "UPDATE async_embed_queue SET status='pending', started_at=NULL WHERE chunk_id=?1",
            [cid],
        )
        .unwrap();
        let drain =
            drain_async_embed_queue(&mut c, AsyncEmbedConfig::default(), 200, |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            })
            .unwrap();
        assert_eq!(drain.completed, 1);
        assert!(pending_embedding_chunks(&c, &model_sha).unwrap().is_empty());
        assert_eq!(async_embed_queue_counts(&c).unwrap().completed, 1);
    }

    #[test]
    fn duplicate_enqueue_is_idempotent() {
        let (_dir, mut c) = test_db();
        let cid = save_one(
            &mut c,
            "Idempotent queue fact.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let models = vec!["m1".to_string()];
        let excl = HashSet::from([cid]);

        let e1 = enqueue_async_embeds(
            &mut c,
            &[cid],
            &models,
            "b1",
            &excl,
            AsyncEmbedConfig::default(),
            10,
        )
        .unwrap();
        assert_eq!(e1.enqueued_jobs, 1);
        assert_eq!(e1.deduplicated_jobs, 0);
        assert_eq!(e1.queued_chunk_ids, vec![cid]);

        let e2 = enqueue_async_embeds(
            &mut c,
            &[cid],
            &models,
            "b2",
            &excl,
            AsyncEmbedConfig::default(),
            20,
        )
        .unwrap();
        assert_eq!(e2.enqueued_jobs, 0);
        assert_eq!(e2.deduplicated_jobs, 1);
        assert_eq!(e2.queued_chunk_ids, vec![cid]);
        assert_eq!(e2.pending_count, 1);
        assert_eq!(enqueue_report_to_json(&e2)["status"], "pending");

        let rows: i64 = c
            .query_row("SELECT COUNT(*) FROM async_embed_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);

        // Drain once, then re-enqueue: stays completed and deduplicated.
        drain_async_embed_queue(&mut c, AsyncEmbedConfig::default(), 30, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        let e3 = enqueue_async_embeds(
            &mut c,
            &[cid],
            &models,
            "b3",
            &excl,
            AsyncEmbedConfig::default(),
            40,
        )
        .unwrap();
        assert_eq!(e3.enqueued_jobs, 0);
        assert_eq!(e3.deduplicated_jobs, 1);
        assert!(e3.queued_chunk_ids.is_empty());
        assert_eq!(enqueue_report_to_json(&e3)["status"], "completed");
        assert_eq!(async_embed_queue_counts(&c).unwrap().completed, 1);
    }

    #[test]
    fn bounded_retries_exponential_backoff_and_terminal_failed() {
        assert_eq!(async_embed_backoff_secs(1, 2, 10), 2);
        assert_eq!(async_embed_backoff_secs(2, 2, 10), 4);
        assert_eq!(async_embed_backoff_secs(3, 2, 10), 8);
        assert_eq!(async_embed_backoff_secs(4, 2, 10), 10);
        assert_eq!(async_embed_backoff_secs(100, 2, 60), 60);

        let (_dir, mut c) = test_db();
        let cid = save_one(
            &mut c,
            "Retryable memory.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            stale_inflight_secs: 300,
            batch_limit: 16,
        };
        enqueue_async_embeds(
            &mut c,
            &[cid],
            &["m1".to_string()],
            "b1",
            &HashSet::from([cid]),
            cfg,
            100,
        )
        .unwrap();

        let mut calls = 0usize;
        // Attempt 1 at t=100 -> fails, next_retry_at=102.
        let d1 = drain_async_embed_queue(&mut c, cfg, 100, |_, _, _| {
            calls += 1;
            Err(anyhow::anyhow!("boom 1"))
        })
        .unwrap();
        assert_eq!((d1.claimed, d1.retried, d1.failed), (1, 1, 0));

        // At t=101 -> still in backoff window.
        let d_skip = drain_async_embed_queue(&mut c, cfg, 101, |_, _, _| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((d_skip.claimed, d_skip.skipped_backoff), (0, 1));
        assert_eq!(calls, 1);

        // Attempt 2 at t=102 -> fails, next_retry_at=106 (backoff = 4s).
        let d2 = drain_async_embed_queue(&mut c, cfg, 102, |_, _, _| {
            calls += 1;
            Err(anyhow::anyhow!("boom 2"))
        })
        .unwrap();
        assert_eq!((d2.claimed, d2.retried, d2.failed), (1, 1, 0));
        let d_skip2 = drain_async_embed_queue(&mut c, cfg, 105, |_, _, _| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!((d_skip2.claimed, d_skip2.skipped_backoff), (0, 1));

        // Attempt 3 at t=106 -> terminal failed.
        let d3 = drain_async_embed_queue(&mut c, cfg, 106, |_, _, _| {
            calls += 1;
            Err(anyhow::anyhow!("boom 3"))
        })
        .unwrap();
        assert_eq!((d3.claimed, d3.retried, d3.failed), (1, 0, 1));
        assert_eq!(async_embed_queue_counts(&c).unwrap().failed, 1);
        assert!(pending_embedding_chunks(&c, "m1").unwrap().is_empty());

        // Subsequent drain never claims terminal failed row.
        let d4 = drain_async_embed_queue(&mut c, cfg, 9999, |_, _, _| {
            calls += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(d4.claimed, 0);
        assert_eq!(calls, 3);
    }

    #[test]
    fn cancellation_via_api_forget_and_supersede() {
        let (_dir, mut c) = test_db();
        let c1 = save_one(
            &mut c,
            "Cancel by api.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let c2 = save_one(
            &mut c,
            "Cancel by forget.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let c3 = save_one(
            &mut c,
            "Cancel by supersede.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let models = vec!["m1".to_string()];
        enqueue_async_embeds(
            &mut c,
            &[c1, c2, c3],
            &models,
            "b1",
            &HashSet::from([c1, c2, c3]),
            AsyncEmbedConfig::default(),
            10,
        )
        .unwrap();

        assert_eq!(cancel_for_chunks(&mut c, &[c1], 11).unwrap(), 1);
        forget(&mut c, c2).unwrap();
        remember(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Replacement superseding c3.",
                "observed_at": "2026-12-21",
                "supersedes": c3,
            }]),
            &[],
            "cli",
        )
        .unwrap();

        let counts = async_embed_queue_counts(&c).unwrap();
        assert_eq!(counts.cancelled, 3);
        assert!(pending_embedding_chunks(&c, "m1").unwrap().is_empty());

        let mut embedded = Vec::new();
        let d = drain_async_embed_queue(&mut c, AsyncEmbedConfig::default(), 20, |_, id, _| {
            embedded.push(id);
            Ok(())
        })
        .unwrap();
        assert_eq!(d.claimed, 0);
        assert!(embedded.is_empty());
    }

    #[test]
    fn crash_restart_recovery_reclaims_stale_inflight() {
        let (_dir, mut c) = test_db();
        let stale_retry = save_one(
            &mut c,
            "Stale retryable.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let stale_exhausted = save_one(
            &mut c,
            "Stale exhausted.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let fresh_inflight = save_one(
            &mut c,
            "Fresh inflight.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let cfg = AsyncEmbedConfig {
            max_attempts: 2,
            stale_inflight_secs: 60,
            ..AsyncEmbedConfig::default()
        };
        enqueue_async_embeds(
            &mut c,
            &[stale_retry, stale_exhausted, fresh_inflight],
            &["m1".to_string()],
            "b1",
            &HashSet::from([stale_retry, stale_exhausted, fresh_inflight]),
            cfg,
            100,
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status='in_progress', attempts=1, started_at=100 WHERE chunk_id=?1",
            [stale_retry],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status='in_progress', attempts=2, started_at=100 WHERE chunk_id=?1",
            [stale_exhausted],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status='in_progress', attempts=1, started_at=180 WHERE chunk_id=?1",
            [fresh_inflight],
        )
        .unwrap();

        let reclaimed = reclaim_stale_inflight(&mut c, 200, 60).unwrap();
        assert_eq!(reclaimed, 2);

        let counts = async_embed_queue_counts(&c).unwrap();
        assert_eq!(counts.pending, 1);
        assert_eq!(counts.failed, 1);
        assert_eq!(counts.in_progress, 1);

        let drain = drain_async_embed_queue(&mut c, cfg, 200, |conn, id, mid| {
            assert_eq!(id, stale_retry);
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(drain.completed, 1);
    }

    #[test]
    fn superseded_and_deleted_rows_never_resurrected() {
        let (_dir, mut c) = test_db();
        let pre_deleted = save_one(
            &mut c,
            "Deleted before drain.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let pre_superseded = save_one(
            &mut c,
            "Superseded before drain.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let race_deleted = save_one(
            &mut c,
            "Deleted during embed.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let live_peer = save_one(
            &mut c,
            "Live peer fact.",
            "fact",
            "alpha",
            "2026-12-10",
            None,
        );
        seed_chunk_vector(&c, "m1", live_peer, &unit_with_cosine(0.95));

        enqueue_async_embeds(
            &mut c,
            &[pre_deleted, pre_superseded, race_deleted],
            &["m1".to_string()],
            "b1",
            &HashSet::from([pre_deleted, pre_superseded, race_deleted]),
            AsyncEmbedConfig::default(),
            10,
        )
        .unwrap();

        // Bypass cancel hooks with direct SQL to verify drain-time liveness guard directly.
        c.execute(
            "UPDATE sources SET status='deleted' WHERE id=?1",
            [source_of(&c, pre_deleted)],
        )
        .unwrap();
        c.execute(
            "UPDATE sources SET status='superseded' WHERE id=?1",
            [source_of(&c, pre_superseded)],
        )
        .unwrap();
        assert_eq!(
            pending_embedding_chunks(&c, "m1").unwrap(),
            vec![race_deleted]
        );

        let mut called_for = Vec::new();
        let drain =
            drain_async_embed_queue(&mut c, AsyncEmbedConfig::default(), 20, |conn, id, mid| {
                called_for.push(id);
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                if id == race_deleted {
                    conn.execute(
                        "UPDATE sources SET status='deleted' WHERE id=?1",
                        [source_of(conn, id)],
                    )?;
                }
                Ok(())
            })
            .unwrap();

        assert_eq!(called_for, vec![race_deleted]);
        assert_eq!(drain.dropped, 3);
        assert_eq!(drain.completed, 0);
        assert!(drain.hints_by_chunk.is_empty());
        assert_eq!(status_of(&c, pre_deleted), "deleted");
        assert_eq!(status_of(&c, pre_superseded), "superseded");
        assert_eq!(status_of(&c, race_deleted), "deleted");
    }

    #[derive(Clone)]
    struct ReplaySeed {
        text: &'static str,
        kind: &'static str,
        scope: &'static str,
        observed: &'static str,
        session: Option<&'static str>,
        cos_m1: Option<f64>,
        cos_m2: Option<f64>,
        ortho_axis: Option<usize>,
    }

    fn replay_vec(item: &ReplaySeed, model_idx: usize) -> Vec<f64> {
        if let Some(axis) = item.ortho_axis {
            return ortho_vec(axis);
        }
        let cos = if model_idx == 0 {
            item.cos_m1.unwrap_or(0.0)
        } else {
            item.cos_m2.unwrap_or(0.0)
        };
        unit_with_cosine(cos)
    }

    fn frozen_replay_set() -> (Vec<ReplaySeed>, Vec<ReplaySeed>) {
        let existing = vec![
            ReplaySeed {
                text: "Fix retry loop in daemon socket reconnect.",
                kind: "fix",
                scope: "alpha",
                observed: "2026-12-01",
                session: Some("orig-fix-1"),
                cos_m1: Some(0.96),
                cos_m2: Some(0.94),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Staging postgres listens on port 5432 in alpha.",
                kind: "fact",
                scope: "alpha",
                observed: "2026-12-02",
                session: None,
                cos_m1: Some(0.89),
                cos_m2: Some(0.85),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Fix Windows path normalization in index scanner.",
                kind: "fix",
                scope: "alpha",
                observed: "2026-12-03",
                session: Some("orig-fix-2"),
                cos_m1: Some(0.84),
                cos_m2: Some(0.82),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Borderline below threshold across two models.",
                kind: "fact",
                scope: "alpha",
                observed: "2026-12-04",
                session: None,
                cos_m1: Some(0.82),
                cos_m2: Some(0.74), // mean = 0.78 <= 0.80
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Cross-scope identical vector in beta must never hint alpha.",
                kind: "fix",
                scope: "beta",
                observed: "2026-12-05",
                session: Some("beta-fix"),
                cos_m1: Some(0.99),
                cos_m2: Some(0.99),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Personal secret vector must never leak.",
                kind: "fact",
                scope: "personal",
                observed: "2026-12-06",
                session: None,
                cos_m1: Some(0.99),
                cos_m2: Some(0.99),
                ortho_axis: None,
            },
        ];
        let incoming = vec![
            ReplaySeed {
                text: "Fixed daemon socket reconnect retry loop again.",
                kind: "fix",
                scope: "alpha",
                observed: "2026-12-15",
                session: Some("sess-a"),
                cos_m1: Some(1.0),
                cos_m2: Some(1.0),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Second fix without explicit session key.",
                kind: "fix",
                scope: "alpha",
                observed: "2026-12-16",
                session: None,
                cos_m1: Some(1.0),
                cos_m2: Some(1.0),
                ortho_axis: None,
            },
            ReplaySeed {
                text: "Unrelated alpha fact on orthogonal axis.",
                kind: "fact",
                scope: "alpha",
                observed: "2026-12-17",
                session: None,
                cos_m1: None,
                cos_m2: None,
                ortho_axis: Some(10),
            },
        ];
        (existing, incoming)
    }

    type ReplayOutcome = (HashMap<i64, Vec<Value>>, Vec<(i64, String, String)>);

    #[test]
    fn supersession_and_recurrence_parity_vs_sync_on_seeded_replay() {
        let (existing, incoming) = frozen_replay_set();
        let models = vec!["m1".to_string(), "m2".to_string()];

        let run_replay = |is_async: bool| -> ReplayOutcome {
            let (_dir, mut c) = test_db();
            for item in &existing {
                let cid = save_one(
                    &mut c,
                    item.text,
                    item.kind,
                    item.scope,
                    item.observed,
                    item.session,
                );
                for (mi, m) in models.iter().enumerate() {
                    seed_chunk_vector(&c, m, cid, &replay_vec(item, mi));
                }
            }

            let mut stored_rows = Vec::new();
            let mut active_saved = Vec::new();
            let mut fix_sessions = HashMap::new();
            let mut exclude_ids = HashSet::new();
            let mut chunk_vecs: HashMap<i64, (Vec<f64>, Vec<f64>)> = HashMap::new();

            for item in &incoming {
                let cid = save_one(
                    &mut c,
                    item.text,
                    item.kind,
                    item.scope,
                    item.observed,
                    item.session,
                );
                exclude_ids.insert(cid);
                let idx = stored_rows.len();
                stored_rows.push(json!({"id": cid, "kind": item.kind, "scope": item.scope}));
                if item.scope != "personal" {
                    active_saved.push((idx, cid, item.scope.to_string()));
                }
                if item.kind == "fix" {
                    fix_sessions.insert(cid, item.session);
                }
                chunk_vecs.insert(cid, (replay_vec(item, 0), replay_vec(item, 1)));
            }

            if !is_async {
                for (&cid, (v1, v2)) in &chunk_vecs {
                    seed_chunk_vector(&c, "m1", cid, v1);
                    seed_chunk_vector(&c, "m2", cid, v2);
                }
                attach_possible_supersedes(
                    &c,
                    &mut stored_rows,
                    &active_saved,
                    &exclude_ids,
                    &models,
                    SUPERSESSION_COSINE_THRESHOLD,
                )
                .unwrap();
                record_fix_recurrences(&mut c, &stored_rows, &fix_sessions);
                let mut hints = HashMap::new();
                for row in stored_rows {
                    if let Some(arr) = row["possible_supersedes"].as_array() {
                        hints.insert(row["id"].as_i64().unwrap(), arr.clone());
                    }
                }
                (hints, recurrence_rows(&c))
            } else {
                let ids: Vec<i64> = active_saved.iter().map(|(_, cid, _)| *cid).collect();
                enqueue_async_embeds(
                    &mut c,
                    &ids,
                    &models,
                    "replay-batch",
                    &exclude_ids,
                    AsyncEmbedConfig::default(),
                    100,
                )
                .unwrap();
                // Verify hints wait until BOTH models finish for a chunk.
                let first_model_only = drain_async_embed_queue(
                    &mut c,
                    AsyncEmbedConfig {
                        batch_limit: 1,
                        ..AsyncEmbedConfig::default()
                    },
                    100,
                    |conn, id, mid| {
                        let (v1, v2) = &chunk_vecs[&id];
                        seed_chunk_vector(conn, mid, id, if mid == "m1" { v1 } else { v2 });
                        Ok(())
                    },
                )
                .unwrap();
                assert!(first_model_only.hints_by_chunk.is_empty());

                let rest = drain_async_embed_queue(
                    &mut c,
                    AsyncEmbedConfig::default(),
                    100,
                    |conn, id, mid| {
                        let (v1, v2) = &chunk_vecs[&id];
                        seed_chunk_vector(conn, mid, id, if mid == "m1" { v1 } else { v2 });
                        Ok(())
                    },
                )
                .unwrap();
                assert!(rest.recurrences_recorded > 0);
                // Confirm persisted hints in async_embed_queue match returned hints.
                for (&cid, h) in &rest.hints_by_chunk {
                    assert_eq!(persisted_async_hints(&c, cid).unwrap().as_ref(), Some(h));
                }
                (rest.hints_by_chunk, recurrence_rows(&c))
            }
        };

        let (sync_hints, sync_recs) = run_replay(false);
        let (async_hints, async_recs) = run_replay(true);

        assert!(!sync_hints.is_empty());
        assert!(!sync_recs.is_empty());
        assert_eq!(async_hints, sync_hints);
        assert_eq!(async_recs, sync_recs);
    }

    #[test]
    fn one_switch_rollback_to_sync_mode() {
        let (dir, mut c) = test_db();
        let (model_dir, model_sha) = write_dummy_model(dir.path(), "rollback");

        let r_async = remember_with_embed_mode(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Saved under opt-in async garnet735.", "observed_at": "2026-12-20"}]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let id_async = r_async["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(r_async["embeddings"]["mode"], "async");
        assert_eq!(r_async["embeddings"]["status"], "pending");
        assert_eq!(
            pending_embedding_chunks(&c, &model_sha).unwrap(),
            vec![id_async]
        );

        // Flip mode switch back to AsyncEmbedMode::Sync.
        let r_sync = remember_with_embed_mode(
            &mut c,
            &json!([{"kind": "fact", "scope": "alpha", "text": "Saved after rollback to sync topaz735.", "observed_at": "2026-12-20"}]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::Sync,
        )
        .unwrap();
        let id_sync = r_sync["stored"][0]["id"].as_i64().unwrap();
        // Sync report never emits async queue fields.
        assert!(r_sync["embeddings"].get("mode").is_none());
        assert!(r_sync["embeddings"].get("queued_chunk_ids").is_none());
        // The rolled-back sync save was not added to async_embed_queue.
        assert_eq!(
            pending_embedding_chunks(&c, &model_sha).unwrap(),
            vec![id_async]
        );
        assert!(lexical_finds(&c, "garnet735", id_async));
        assert!(lexical_finds(&c, "topaz735", id_sync));
    }

    #[test]
    #[ignore = "writes docs/benchmarks/memory-735-async-embed.json when FOOTNOTE_RUN_BENCHES=1"]
    fn benchmark_735_async_embed_json() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            eprintln!(
                "skipping benchmark_735_async_embed_json (set FOOTNOTE_RUN_BENCHES=1 to run)"
            );
            return;
        }
        let model_id = "bench-m1".to_string();
        let n_seed = 40usize;
        let n_ops = 30usize;
        let sim_encoder_delay = Duration::from_millis(15);

        let build_seeded_db = |dir: &Path| -> Connection {
            let mut c = footnote_search::store::open(&dir.join("bench.db"), true).unwrap();
            for i in 0..n_seed {
                let cid = save_one(
                    &mut c,
                    &format!("Seeded benchmark memory {i} for orchard service tuning."),
                    if i % 3 == 0 { "fix" } else { "fact" },
                    "alpha",
                    "2026-12-01",
                    (i % 3 == 0).then_some("seed-sess"),
                );
                let cos = if i < 3 {
                    0.95 - (i as f64) * 0.04
                } else {
                    0.40
                };
                seed_chunk_vector(&c, &model_id, cid, &unit_with_cosine(cos));
            }
            c
        };

        // --- A. Sync vs Async save latency (pure overhead = 0ms, simulated encoder = 15ms) ---
        let run_latency_trial = |delay: Duration| -> Value {
            let dir_sync = tempfile::tempdir().unwrap();
            let mut c_sync = build_seeded_db(dir_sync.path());
            let mut sync_ms = Vec::with_capacity(n_ops);
            for i in 0..n_ops {
                let t0 = Instant::now();
                let cid = save_one(
                    &mut c_sync,
                    &format!("Sync trial memory {i} delay {} ms.", delay.as_millis()),
                    if i % 2 == 0 { "fix" } else { "fact" },
                    "alpha",
                    "2026-12-20",
                    (i % 2 == 0).then_some("bench-sync"),
                );
                if !delay.is_zero() {
                    std::thread::sleep(delay);
                }
                seed_chunk_vector(&c_sync, &model_id, cid, &unit_with_cosine(1.0));
                let mut stored = vec![
                    json!({"id": cid, "kind": if i % 2 == 0 { "fix" } else { "fact" }, "scope": "alpha"}),
                ];
                let active = vec![(0usize, cid, "alpha".to_string())];
                let excl = HashSet::from([cid]);
                attach_possible_supersedes(
                    &c_sync,
                    &mut stored,
                    &active,
                    &excl,
                    std::slice::from_ref(&model_id),
                    SUPERSESSION_COSINE_THRESHOLD,
                )
                .unwrap();
                let mut fs = HashMap::new();
                if i % 2 == 0 {
                    fs.insert(cid, Some("bench-sync"));
                }
                record_fix_recurrences(&mut c_sync, &stored, &fs);
                sync_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
            }

            let dir_async = tempfile::tempdir().unwrap();
            let mut c_async = build_seeded_db(dir_async.path());
            let mut async_ms = Vec::with_capacity(n_ops);
            let mut raw_ms = Vec::with_capacity(n_ops);
            let mut commit_times = HashMap::new();
            let mut saved_ids = Vec::with_capacity(n_ops);
            for i in 0..n_ops {
                let token = format!("benchrawtoken{i}x");
                let t0 = Instant::now();
                let cid = save_one(
                    &mut c_async,
                    &format!(
                        "Async trial memory {i} delay {} ms {token}.",
                        delay.as_millis()
                    ),
                    if i % 2 == 0 { "fix" } else { "fact" },
                    "alpha",
                    "2026-12-20",
                    (i % 2 == 0).then_some("bench-async"),
                );
                enqueue_async_embeds(
                    &mut c_async,
                    &[cid],
                    std::slice::from_ref(&model_id),
                    &format!("bench-b-{i}"),
                    &HashSet::from([cid]),
                    AsyncEmbedConfig::default(),
                    1000 + i as i64,
                )
                .unwrap();
                let elapsed = t0.elapsed().as_secs_f64() * 1000.0;
                async_ms.push(elapsed);
                commit_times.insert(cid, Instant::now());
                saved_ids.push(cid);

                let r0 = Instant::now();
                assert!(lexical_finds(&c_async, &token, cid));
                raw_ms.push(r0.elapsed().as_secs_f64() * 1000.0);
            }

            let mut drain_lag_ms = Vec::with_capacity(n_ops);
            let drain = drain_async_embed_queue(
                &mut c_async,
                AsyncEmbedConfig {
                    batch_limit: n_ops,
                    ..AsyncEmbedConfig::default()
                },
                1000 + n_ops as i64,
                |conn, id, mid| {
                    if !delay.is_zero() {
                        std::thread::sleep(delay);
                    }
                    seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                    if let Some(t_commit) = commit_times.get(&id) {
                        drain_lag_ms.push(t_commit.elapsed().as_secs_f64() * 1000.0);
                    }
                    Ok(())
                },
            )
            .unwrap();
            assert_eq!(drain.completed, n_ops);
            assert!(
                pending_embedding_chunks(&c_async, &model_id)
                    .unwrap()
                    .is_empty()
            );

            let sync_stats = latency_stats_ms(&sync_ms);
            let async_stats = latency_stats_ms(&async_ms);
            let sp50 = sync_stats["p50_ms"].as_f64().unwrap()
                / async_stats["p50_ms"].as_f64().unwrap().max(0.001);
            let sp95 = sync_stats["p95_ms"].as_f64().unwrap()
                / async_stats["p95_ms"].as_f64().unwrap().max(0.001);

            json!({
                "simulated_encoder_delay_ms": delay.as_millis(),
                "operations": n_ops,
                "sync_save_latency": sync_stats,
                "async_save_latency": async_stats,
                "save_latency_speedup_p50": (sp50 * 100.0).round() / 100.0,
                "save_latency_speedup_p95": (sp95 * 100.0).round() / 100.0,
                "lexical_read_after_write": latency_stats_ms(&raw_ms),
                "queue_drain_lag": latency_stats_ms(&drain_lag_ms),
                "pending_after_drain": 0,
            })
        };

        let pure_overhead = run_latency_trial(Duration::ZERO);
        let simulated_15ms = run_latency_trial(sim_encoder_delay);

        // --- B. Retry rate, backoff, and terminal failure under deterministic fault injection ---
        let dir_retry = tempfile::tempdir().unwrap();
        let mut c_retry =
            footnote_search::store::open(&dir_retry.path().join("retry.db"), true).unwrap();
        let n_jobs = 20usize;
        let retry_cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            stale_inflight_secs: 300,
            batch_limit: n_jobs,
        };
        let mut job_ids = Vec::with_capacity(n_jobs);
        for i in 0..n_jobs {
            let cid = save_one(
                &mut c_retry,
                &format!("Retry bench item {i}."),
                "fact",
                "alpha",
                "2026-12-20",
                None,
            );
            job_ids.push(cid);
        }
        enqueue_async_embeds(
            &mut c_retry,
            &job_ids,
            std::slice::from_ref(&model_id),
            "retry-bench",
            &job_ids.iter().copied().collect(),
            retry_cfg,
            1000,
        )
        .unwrap();
        let mut seen_attempts: HashMap<i64, usize> = HashMap::new();
        let mut total_retried = 0usize;
        let mut total_failed = 0usize;
        let mut total_completed = 0usize;
        for now in [1000, 1002, 1006] {
            let d = drain_async_embed_queue(&mut c_retry, retry_cfg, now, |conn, id, mid| {
                let n = seen_attempts.entry(id).or_default();
                *n += 1;
                let idx = job_ids.iter().position(|&x| x == id).unwrap();
                // 4 items (20%) transient fail once; 1 item (5%) permanent fail.
                if idx == 19 || (idx < 4 && *n == 1) {
                    return Err(anyhow::anyhow!("injected fault"));
                }
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            })
            .unwrap();
            total_retried += d.retried;
            total_failed += d.failed;
            total_completed += d.completed;
        }
        let retry_rate = (total_retried as f64) / (n_jobs as f64);
        let failure_rate = (total_failed as f64) / (n_jobs as f64);

        // --- C. Crash/restart recovery ---
        let dir_rec = tempfile::tempdir().unwrap();
        let mut c_rec =
            footnote_search::store::open(&dir_rec.path().join("recover.db"), true).unwrap();
        let rec_ids: Vec<i64> = (0..6)
            .map(|i| {
                save_one(
                    &mut c_rec,
                    &format!("Crash recovery item {i}."),
                    "fact",
                    "alpha",
                    "2026-12-20",
                    None,
                )
            })
            .collect();
        enqueue_async_embeds(
            &mut c_rec,
            &rec_ids,
            std::slice::from_ref(&model_id),
            "rec-bench",
            &rec_ids.iter().copied().collect(),
            AsyncEmbedConfig {
                max_attempts: 2,
                stale_inflight_secs: 60,
                ..AsyncEmbedConfig::default()
            },
            100,
        )
        .unwrap();
        for (i, &cid) in rec_ids.iter().enumerate() {
            let attempts = if i == 5 { 2 } else { 1 };
            c_rec
                .execute(
                    "UPDATE async_embed_queue SET status='in_progress', attempts=?2, started_at=100 WHERE chunk_id=?1",
                    params![cid, attempts],
                )
                .unwrap();
        }
        let t_rec = Instant::now();
        let reclaimed = reclaim_stale_inflight(&mut c_rec, 200, 60).unwrap();
        let reclaim_ms = (t_rec.elapsed().as_secs_f64() * 1000.0 * 1000.0).round() / 1000.0;
        let rec_drain = drain_async_embed_queue(
            &mut c_rec,
            AsyncEmbedConfig::default(),
            200,
            |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            },
        )
        .unwrap();

        // --- D. Frozen seeded held-out parity ---
        let (existing, incoming) = frozen_replay_set();
        let models = vec!["m1".to_string(), "m2".to_string()];
        let run_parity = |is_async: bool| -> ReplayOutcome {
            let (_dir, mut c) = test_db();
            for item in &existing {
                let cid = save_one(
                    &mut c,
                    item.text,
                    item.kind,
                    item.scope,
                    item.observed,
                    item.session,
                );
                for (mi, m) in models.iter().enumerate() {
                    seed_chunk_vector(&c, m, cid, &replay_vec(item, mi));
                }
            }
            let mut stored_rows = Vec::new();
            let mut active_saved = Vec::new();
            let mut fix_sessions = HashMap::new();
            let mut exclude_ids = HashSet::new();
            let mut vecs = HashMap::new();
            for item in &incoming {
                let cid = save_one(
                    &mut c,
                    item.text,
                    item.kind,
                    item.scope,
                    item.observed,
                    item.session,
                );
                exclude_ids.insert(cid);
                let idx = stored_rows.len();
                stored_rows.push(json!({"id": cid, "kind": item.kind, "scope": item.scope}));
                if item.scope != "personal" {
                    active_saved.push((idx, cid, item.scope.to_string()));
                }
                if item.kind == "fix" {
                    fix_sessions.insert(cid, item.session);
                }
                vecs.insert(cid, (replay_vec(item, 0), replay_vec(item, 1)));
            }
            if !is_async {
                for (&cid, (v1, v2)) in &vecs {
                    seed_chunk_vector(&c, "m1", cid, v1);
                    seed_chunk_vector(&c, "m2", cid, v2);
                }
                attach_possible_supersedes(
                    &c,
                    &mut stored_rows,
                    &active_saved,
                    &exclude_ids,
                    &models,
                    SUPERSESSION_COSINE_THRESHOLD,
                )
                .unwrap();
                record_fix_recurrences(&mut c, &stored_rows, &fix_sessions);
                let mut hints = HashMap::new();
                for row in stored_rows {
                    if let Some(arr) = row["possible_supersedes"].as_array() {
                        hints.insert(row["id"].as_i64().unwrap(), arr.clone());
                    }
                }
                (hints, recurrence_rows(&c))
            } else {
                let ids: Vec<i64> = active_saved.iter().map(|(_, cid, _)| *cid).collect();
                enqueue_async_embeds(
                    &mut c,
                    &ids,
                    &models,
                    "parity",
                    &exclude_ids,
                    AsyncEmbedConfig::default(),
                    100,
                )
                .unwrap();
                let d = drain_async_embed_queue(
                    &mut c,
                    AsyncEmbedConfig::default(),
                    100,
                    |conn, id, mid| {
                        let (v1, v2) = &vecs[&id];
                        seed_chunk_vector(conn, mid, id, if mid == "m1" { v1 } else { v2 });
                        Ok(())
                    },
                )
                .unwrap();
                (d.hints_by_chunk, recurrence_rows(&c))
            }
        };
        let (sh, sr) = run_parity(false);
        let (ah, ar) = run_parity(true);
        let parity_ok = sh == ah && sr == ar;
        assert!(parity_ok);

        let sync_clean_dir = tempfile::tempdir().unwrap();
        let mut sync_clean_db =
            footnote_search::store::open(&sync_clean_dir.path().join("clean.db"), true).unwrap();
        save_one(
            &mut sync_clean_db,
            "Default sync check.",
            "fact",
            "alpha",
            "2026-12-20",
            None,
        );
        let sync_default_table_absent = !has_queue_table(&sync_clean_db);

        let report = json!({
            "issue": 735,
            "benchmark": "memory-735-async-embed",
            "methodology": {
                "kind": "synthetic_local",
                "note": "Deterministic local SQLite benchmark using 384-dim quantized vectors. Pure overhead (0ms) isolates SQLite/FTS5/queue cost; simulated_encoder_15ms adds a calibrated 15ms sleep per uncached encode job to model local CPU embedding latency without external model downloads.",
                "seeded_memories": n_seed,
                "operations_per_trial": n_ops,
                "vector_dim": 384,
            },
            "environment": {
                "os": std::env::consts::OS,
                "arch": std::env::consts::ARCH,
                "logical_cpus": std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(1),
                "build_profile": if cfg!(debug_assertions) { "debug" } else { "release" },
            },
            "sync_default_table_absent": sync_default_table_absent,
            "trials": {
                "pure_overhead": pure_overhead,
                "simulated_encoder_15ms": simulated_15ms,
            },
            "retry_and_backoff": {
                "jobs": n_jobs,
                "completed": total_completed,
                "retries_executed": total_retried,
                "terminal_failed": total_failed,
                "retry_rate": (retry_rate * 1000.0).round() / 1000.0,
                "terminal_failure_rate": (failure_rate * 1000.0).round() / 1000.0,
                "backoff_sequence_secs": [
                    async_embed_backoff_secs(1, 2, 60),
                    async_embed_backoff_secs(2, 2, 60),
                    async_embed_backoff_secs(3, 2, 60),
                ],
                "max_attempts": 3,
            },
            "restart_recovery": {
                "simulated_inflight_rows": 6,
                "reclaimed_rows": reclaimed,
                "reclaim_latency_ms": reclaim_ms,
                "requeued_and_completed": rec_drain.completed,
                "reclaimed_terminal_failed": async_embed_queue_counts(&c_rec).unwrap().failed,
            },
            "supersession_and_recurrence_parity": {
                "replay_existing_count": existing.len(),
                "replay_incoming_count": incoming.len(),
                "models": models,
                "sync_hint_chunks": sh.len(),
                "async_hint_chunks": ah.len(),
                "sync_recurrence_rows": sr.len(),
                "async_recurrence_rows": ar.len(),
                "parity_ok": parity_ok,
                "mismatches": usize::from(!parity_ok),
            },
        });

        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .and_then(Path::parent)
            .unwrap();
        let out_path = repo_root.join("docs/benchmarks/memory-735-async-embed.json");
        std::fs::create_dir_all(out_path.parent().unwrap()).unwrap();
        std::fs::write(
            &out_path,
            serde_json::to_string_pretty(&report).unwrap() + "\n",
        )
        .unwrap();
    }

    #[test]
    fn async_embed_mode_from_str_opt_defaults_and_overrides() {
        assert_eq!(
            AsyncEmbedMode::from_str_opt(None, AsyncEmbedMode::OptInAsync),
            AsyncEmbedMode::OptInAsync
        );
        assert_eq!(
            AsyncEmbedMode::from_str_opt(Some(""), AsyncEmbedMode::Sync),
            AsyncEmbedMode::Sync
        );
        assert_eq!(
            AsyncEmbedMode::from_str_opt(Some("unknown"), AsyncEmbedMode::OptInAsync),
            AsyncEmbedMode::OptInAsync
        );
        for raw in ["async", "ASYNC", " 1 ", "true", "on"] {
            assert_eq!(
                AsyncEmbedMode::from_str_opt(Some(raw), AsyncEmbedMode::Sync),
                AsyncEmbedMode::OptInAsync,
                "raw={raw:?}"
            );
        }
        for raw in ["sync", "SYNC", "0", "false", "OFF"] {
            assert_eq!(
                AsyncEmbedMode::from_str_opt(Some(raw), AsyncEmbedMode::OptInAsync),
                AsyncEmbedMode::Sync,
                "raw={raw:?}"
            );
        }
    }

    #[test]
    fn has_pending_async_embeds_is_readonly_and_tracks_queue_state() {
        let (_dir, mut c) = test_db();
        assert!(!has_pending_async_embeds(&c).unwrap());
        assert!(
            !has_table(&c, ASYNC_EMBED_QUEUE_TABLE).unwrap(),
            "read-only check must not create async_embed_queue"
        );

        let saved = remember(
            &mut c,
            &json!([{"text": "pending queue probe", "kind": "fact", "scope": "p", "observed_at": "2026-12-21"}]),
            &[],
            "cli",
        )
        .unwrap();
        let cid = saved["stored"][0]["id"].as_i64().unwrap();
        enqueue_async_embeds(
            &mut c,
            &[cid],
            &["m1".to_string()],
            "b1",
            &HashSet::new(),
            AsyncEmbedConfig::default(),
            10,
        )
        .unwrap();
        assert!(has_pending_async_embeds(&c).unwrap());

        c.execute(
            "UPDATE async_embed_queue SET status = 'in_progress' WHERE chunk_id = ?1",
            [cid],
        )
        .unwrap();
        assert!(has_pending_async_embeds(&c).unwrap());

        c.execute(
            "UPDATE async_embed_queue SET status = 'completed' WHERE chunk_id = ?1",
            [cid],
        )
        .unwrap();
        assert!(!has_pending_async_embeds(&c).unwrap());

        c.execute(
            "UPDATE async_embed_queue SET status = 'failed' WHERE chunk_id = ?1",
            [cid],
        )
        .unwrap();
        assert!(!has_pending_async_embeds(&c).unwrap());

        c.execute(
            "UPDATE async_embed_queue SET status = 'cancelled' WHERE chunk_id = ?1",
            [cid],
        )
        .unwrap();
        assert!(!has_pending_async_embeds(&c).unwrap());
    }

    #[test]
    fn opt_in_async_enqueues_atomically_with_save_tx() {
        let (dir, mut c) = test_db();
        let db_path = dir.path().join("memory.db");
        let (model_dir, model_sha) = write_dummy_model(dir.path(), "atomic820");

        let saved = remember_with_embed_mode(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Atomic save and enqueue token onyx820tx.",
                "observed_at": "2026-12-22"
            }]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let cid = saved["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(saved["embeddings"]["mode"], "async");
        assert_eq!(saved["embeddings"]["status"], "pending");
        assert_eq!(saved["embeddings"]["enqueued_jobs"], 1);

        // Fresh reader sees both the indexed memory and its pending queue row immediately.
        let reader = Connection::open(&db_path).unwrap();
        assert_eq!(status_of(&reader, cid), "indexed");
        assert_eq!(
            pending_embedding_chunks(&reader, &model_sha).unwrap(),
            vec![cid]
        );
        drop(reader);

        // Outer-tx rollback after savepoint commit rolls back both memory and queue rows.
        let mut tx = c
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
            .unwrap();
        let rb_payload = json!({
            "kind": "fact",
            "scope": "alpha",
            "text": "Rolled back together token jasper820rb.",
            "observed_at": "2026-12-22"
        });
        let item = parse_remember_item(&tx, &rb_payload, "cli", None).unwrap();
        let mut batch = SaveBatch::new(&tx, "cli", None);
        batch.save(&tx, item).unwrap();
        let rb_cid = batch.active_saved[0].1;
        let sp = tx.savepoint().unwrap();
        enqueue_async_embeds_in_tx(
            &sp,
            &[rb_cid],
            std::slice::from_ref(&model_sha),
            "rb-batch",
            &batch.exclude_ids,
            AsyncEmbedConfig::default(),
            batch.saved_now,
        )
        .unwrap();
        sp.commit().unwrap();
        tx.rollback().unwrap();

        let chunk_exists: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM chunks WHERE id = ?1)",
                [rb_cid],
                |r| r.get(0),
            )
            .unwrap();
        let queue_exists: bool = c
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM async_embed_queue WHERE chunk_id = ?1)",
                [rb_cid],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!chunk_exists);
        assert!(!queue_exists);
    }

    #[test]
    fn reconcile_missing_async_embeds_recovers_failed_enqueue() {
        let (dir, mut c) = test_db();
        let (model_dir, model_sha) = write_dummy_model(dir.path(), "reconcile820");
        let existing_fix = save_one(
            &mut c,
            "Prior daemon timeout fix for reconciliation opal820.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-sess"),
        );
        seed_chunk_vector(&c, &model_sha, existing_fix, &unit_with_cosine(1.0));

        // Force initial enqueue failure via trigger, leaving the memory durably indexed.
        ensure_async_embed_queue(&c).unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_reconcile_queue_insert
             BEFORE INSERT ON async_embed_queue
             BEGIN
                 SELECT RAISE(ABORT, 'simulated transient queue failure');
             END;",
        )
        .unwrap();
        let saved = remember_with_embed_mode(
            &mut c,
            &json!([{
                "kind": "fix",
                "scope": "alpha",
                "text": "Recovered daemon timeout fix after failed enqueue opal820.",
                "observed_at": "2026-12-22",
                "session": "rec-sess-820"
            }]),
            std::slice::from_ref(&model_dir),
            "cli",
            None,
            None,
            AsyncEmbedMode::OptInAsync,
        )
        .unwrap();
        let recovered_fix = saved["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(saved["embeddings"]["status"], "enqueue_failed");
        assert_eq!(status_of(&c, recovered_fix), "indexed");
        assert!(pending_embedding_chunks(&c, &model_sha).unwrap().is_empty());

        // Drop trigger and reconcile explicitly; second call is idempotent.
        c.execute_batch("DROP TRIGGER fail_reconcile_queue_insert;")
            .unwrap();
        assert_eq!(
            reconcile_missing_async_embeds(
                &mut c,
                std::slice::from_ref(&model_sha),
                AsyncEmbedConfig::default(),
                500,
            )
            .unwrap(),
            1
        );
        assert_eq!(
            reconcile_missing_async_embeds(
                &mut c,
                std::slice::from_ref(&model_sha),
                AsyncEmbedConfig::default(),
                501,
            )
            .unwrap(),
            0
        );
        assert_eq!(
            pending_embedding_chunks(&c, &model_sha).unwrap(),
            vec![recovered_fix]
        );

        // Drain recovers vector, possible_supersedes hints, and memory_recurrences.
        let drain =
            drain_async_embed_queue(&mut c, AsyncEmbedConfig::default(), 502, |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            })
            .unwrap();
        assert_eq!(drain.completed, 1);
        assert!(drain.hints_by_chunk.contains_key(&recovered_fix));
        let hints = persisted_async_hints(&c, recovered_fix).unwrap().unwrap();
        assert!(hints.iter().any(|h| h["id"].as_i64() == Some(existing_fix)));
        let recs = recurrence_rows(&c);
        assert!(recs.contains(&(
            source_of(&c, existing_fix),
            "rec-sess-820".to_string(),
            "possible_supersedes".to_string()
        )));

        // drain_async_embed_queue_with_models also triggers reconciliation before claiming.
        let extra = save_one(
            &mut c,
            "Unqueued memory discovered by drain_with_models beryl820.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        assert!(pending_embedding_chunks(&c, &model_sha).unwrap().is_empty());
        let with_models = drain_async_embed_queue_with_models(
            &mut c,
            std::slice::from_ref(&model_dir),
            AsyncEmbedConfig::default(),
            600,
        )
        .unwrap();
        assert_eq!(with_models.claimed, 1);
        assert_eq!(
            pending_embedding_chunks(&c, &model_sha).unwrap(),
            vec![extra]
        );
    }

    #[test]
    fn drain_retries_when_enrichment_fails_before_completed() {
        let (_dir, mut c) = test_db();
        let model = "m1".to_string();
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            ..AsyncEmbedConfig::default()
        };
        let existing_fix = save_one(
            &mut c,
            "Original cache invalidation fix topaz820.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-820"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        // Sub-case A: failure while updating hints_json keeps job non-completed and retries.
        let fix_a = save_one(
            &mut c,
            "Follow-up cache invalidation fix topaz820a.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("retry-hints-820"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_a],
            std::slice::from_ref(&model),
            "enrich-a",
            &HashSet::from([fix_a]),
            cfg,
            1000,
        )
        .unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_hints_update
             BEFORE UPDATE OF hints_json ON async_embed_queue
             BEGIN
                 SELECT RAISE(ABORT, 'simulated hints update failure');
             END;",
        )
        .unwrap();
        let d1 = drain_async_embed_queue(&mut c, cfg, 1000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d1.completed, 0);
        assert_eq!(d1.retried, 1);
        let (st1, err1): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_a],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st1, "pending");
        assert!(
            err1.as_deref()
                .unwrap_or("")
                .contains("simulated hints update failure")
        );
        assert!(persisted_async_hints(&c, fix_a).unwrap().is_none());

        c.execute_batch("DROP TRIGGER fail_hints_update;").unwrap();
        let d2 = drain_async_embed_queue(&mut c, cfg, 1002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d2.completed, 1);
        let hints_a = persisted_async_hints(&c, fix_a).unwrap().unwrap();
        assert!(
            hints_a
                .iter()
                .any(|h| h["id"].as_i64() == Some(existing_fix))
        );
        assert!(recurrence_rows(&c).contains(&(
            source_of(&c, existing_fix),
            "retry-hints-820".to_string(),
            "possible_supersedes".to_string()
        )));

        // Sub-case B: failure while inserting memory_recurrences keeps job non-completed and retries.
        let fix_b = save_one(
            &mut c,
            "Second cache invalidation fix topaz820b.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("retry-rec-820"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_b],
            std::slice::from_ref(&model),
            "enrich-b",
            &HashSet::from([fix_b]),
            cfg,
            2000,
        )
        .unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_recurrence_insert
             BEFORE INSERT ON memory_recurrences
             BEGIN
                 SELECT RAISE(ABORT, 'simulated recurrence failure');
             END;",
        )
        .unwrap();
        let d3 = drain_async_embed_queue(&mut c, cfg, 2000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d3.completed, 0);
        assert_eq!(d3.retried, 1);
        let (st3, err3): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_b],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st3, "pending");
        assert!(
            err3.as_deref()
                .unwrap_or("")
                .contains("simulated recurrence failure")
        );

        c.execute_batch("DROP TRIGGER fail_recurrence_insert;")
            .unwrap();
        let d4 = drain_async_embed_queue(&mut c, cfg, 2002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d4.completed, 1);
        // Matches both `existing_fix` and `fix_a` (same unit vector in scope "alpha").
        assert_eq!(d4.recurrences_recorded, 2);
        let hints_b = persisted_async_hints(&c, fix_b).unwrap().unwrap();
        assert!(
            hints_b
                .iter()
                .any(|h| h["id"].as_i64() == Some(existing_fix))
        );
        assert!(recurrence_rows(&c).contains(&(
            source_of(&c, existing_fix),
            "retry-rec-820".to_string(),
            "possible_supersedes".to_string()
        )));
    }

    #[test]
    fn requeue_failed_for_models_resets_only_active_matching_model_rows() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
        let model_a_dir = dir.path().join("model-a");
        let model_b_dir = dir.path().join("model-b");
        for (d, dim) in [(&model_a_dir, 384), (&model_b_dir, 512)] {
            std::fs::create_dir_all(d).unwrap();
            std::fs::write(
                d.join("manifest.json"),
                json!({
                    "runtime": "onnx",
                    "files": {},
                    "pooling": "attention-mask-mean-l2",
                    "query_prefix": "",
                    "passage_prefix": "",
                    "max_length": 512,
                    "dimension": dim
                })
                .to_string(),
            )
            .unwrap();
        }
        let (id_a, _) = footnote_search::semantic::identity(&model_a_dir).unwrap();
        let (id_b, _) = footnote_search::semantic::identity(&model_b_dir).unwrap();

        assert!(!has_failed_async_embeds(&c).unwrap());
        assert_eq!(
            requeue_failed_for_models(&mut c, std::slice::from_ref(&model_a_dir), 500).unwrap(),
            0
        );

        let active = save_one(
            &mut c,
            "Active failed memory.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let inactive = save_one(
            &mut c,
            "Retired failed memory.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let other = save_one(
            &mut c,
            "Other model failed memory.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );

        let cfg = AsyncEmbedConfig::default();
        enqueue_async_embeds(
            &mut c,
            &[active, inactive],
            std::slice::from_ref(&id_a),
            "b1",
            &HashSet::new(),
            cfg,
            10,
        )
        .unwrap();
        enqueue_async_embeds(
            &mut c,
            &[other],
            std::slice::from_ref(&id_b),
            "b2",
            &HashSet::new(),
            cfg,
            10,
        )
        .unwrap();

        // Mark all three jobs terminal `failed` and retire `inactive`.
        c.execute(
            "UPDATE async_embed_queue SET status = 'failed', attempts = 3, next_retry_at = 999, last_error = 'boom', started_at = 10",
            [],
        )
        .unwrap();
        let inactive_src = source_of(&c, inactive);
        c.execute(
            "UPDATE sources SET status = 'forgotten' WHERE id = ?1",
            [inactive_src],
        )
        .unwrap();

        assert!(has_failed_async_embeds(&c).unwrap());
        let requeued =
            requeue_failed_for_models(&mut c, std::slice::from_ref(&model_a_dir), 500).unwrap();
        assert_eq!(requeued, 1);

        let row = |cid: i64| -> (String, i64, i64, Option<i64>, Option<String>, i64) {
            c.query_row(
                "SELECT status, attempts, next_retry_at, started_at, last_error, updated_at FROM async_embed_queue WHERE chunk_id = ?1",
                [cid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
            )
            .unwrap()
        };
        assert_eq!(row(active), ("pending".into(), 0, 0, None, None, 500));
        assert_eq!(row(inactive).0, "failed");
        assert_eq!(row(other).0, "failed");
    }

    #[test]
    fn next_async_embed_wake_at_covers_missing_pending_inflight_and_saturation() {
        let (_dir, mut c) = test_db();
        assert_eq!(next_async_embed_wake_at(&c, 300).unwrap(), None);
        assert!(
            !has_table(&c, ASYNC_EMBED_QUEUE_TABLE).unwrap(),
            "next_async_embed_wake_at must not create async_embed_queue"
        );

        ensure_async_embed_queue(&c).unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 300).unwrap(), None);

        let ch_pending = save_one(
            &mut c,
            "Pending wake row.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let ch_inflight = save_one(
            &mut c,
            "Inflight wake row.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let ch_done = save_one(
            &mut c,
            "Terminal wake row.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let cfg = AsyncEmbedConfig::default();
        enqueue_async_embeds(
            &mut c,
            &[ch_pending, ch_inflight, ch_done],
            &["m1".to_string()],
            "b1",
            &HashSet::new(),
            cfg,
            100,
        )
        .unwrap();

        c.execute(
            "UPDATE async_embed_queue SET status = 'completed' WHERE chunk_id = ?1",
            [ch_done],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'failed' WHERE chunk_id = ?1",
            [ch_pending],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'cancelled' WHERE chunk_id = ?1",
            [ch_inflight],
        )
        .unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 300).unwrap(), None);

        // Pending retry only.
        c.execute(
            "UPDATE async_embed_queue SET status = 'pending', next_retry_at = 500 WHERE chunk_id = ?1",
            [ch_pending],
        )
        .unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 300).unwrap(), Some(500));

        // Combined min: inflight lease expires later (120 + 400 = 520 > 500).
        c.execute(
            "UPDATE async_embed_queue SET status = 'in_progress', started_at = 120, updated_at = 999 WHERE chunk_id = ?1",
            [ch_inflight],
        )
        .unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 400).unwrap(), Some(500));

        // Combined min: inflight lease expires earlier (120 + 300 = 420 < 500).
        assert_eq!(next_async_embed_wake_at(&c, 300).unwrap(), Some(420));

        // Negative stale_inflight_secs clamps to 0.
        assert_eq!(next_async_embed_wake_at(&c, -10).unwrap(), Some(120));

        // NULL started_at falls back to updated_at.
        c.execute(
            "UPDATE async_embed_queue SET status = 'cancelled' WHERE chunk_id = ?1",
            [ch_pending],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET started_at = NULL, updated_at = 250 WHERE chunk_id = ?1",
            [ch_inflight],
        )
        .unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 60).unwrap(), Some(310));

        // Saturating math prevents overflow on extreme timestamps.
        c.execute(
            "UPDATE async_embed_queue SET started_at = ?1 WHERE chunk_id = ?2",
            params![i64::MAX - 5, ch_inflight],
        )
        .unwrap();
        assert_eq!(next_async_embed_wake_at(&c, 100).unwrap(), Some(i64::MAX));
    }

    #[test]
    fn drain_async_embed_queue_50_jobs_deterministic_parity_and_alloc_ceiling() {
        const N_JOBS: usize = 50;
        let model_id = "mock-encoder-50".to_string();

        // Build identical sync and async stores with 10 existing memories so supersession
        // hints and fix-recurrence detection are exercised across all 50 incoming jobs.
        let seed_existing = |c: &mut Connection| {
            let items: Vec<Value> = (0..10usize)
                .map(|i| {
                    let scope = match i % 3 {
                        0 => "alpha",
                        1 => "beta",
                        _ => "global",
                    };
                    let kind = if i % 2 == 0 { "fix" } else { "fact" };
                    let mut item = json!({
                        "text": format!("Existing baseline memory {i} for {scope} topic {i}."),
                        "kind": kind,
                        "scope": scope,
                        "observed_at": "2026-12-01",
                    });
                    if kind == "fix" {
                        item["session"] = json!("seed-sess");
                    }
                    item
                })
                .collect();
            let saved = remember(c, &Value::Array(items), &[], "cli").unwrap();
            for (i, row) in saved["stored"].as_array().unwrap().iter().enumerate() {
                let cid = row["id"].as_i64().unwrap();
                let vec = if i < 4 {
                    unit_with_cosine(0.99)
                } else {
                    ortho_vec(10 + i)
                };
                seed_chunk_vector(c, &model_id, cid, &vec);
            }
        };

        let (_dir_sync, mut c_sync) = test_db();
        let (_dir_async, mut c_async) = test_db();
        seed_existing(&mut c_sync);
        seed_existing(&mut c_async);

        let session_labels: Vec<String> = (0..N_JOBS).map(|i| format!("drain50-s{i:02}")).collect();
        let incoming_items: Vec<Value> = session_labels
            .iter()
            .enumerate()
            .map(|(i, sess)| {
                let scope = match i % 3 {
                    0 => "alpha",
                    1 => "beta",
                    _ => "global",
                };
                let kind = if i % 2 == 0 { "fix" } else { "fact" };
                let mut item = json!({
                    "text": format!("Incoming job {i:02} ({kind}) in {scope} for mock drain parity."),
                    "kind": kind,
                    "scope": scope,
                    "observed_at": "2026-12-22",
                });
                if kind == "fix" {
                    item["session"] = json!(sess);
                }
                item
            })
            .collect();

        let sync_res = remember(
            &mut c_sync,
            &Value::Array(incoming_items.clone()),
            &[],
            "cli",
        )
        .unwrap();
        let async_res = remember(&mut c_async, &Value::Array(incoming_items), &[], "cli").unwrap();

        let mut sync_stored = Vec::with_capacity(N_JOBS);
        let mut sync_active = Vec::with_capacity(N_JOBS);
        let mut sync_fix_sessions: HashMap<i64, Option<&str>> = HashMap::new();
        let mut sync_exclude = HashSet::with_capacity(N_JOBS);
        let mut sync_vecs: HashMap<i64, Vec<f64>> = HashMap::with_capacity(N_JOBS);

        let mut async_ids = Vec::with_capacity(N_JOBS);
        let mut async_exclude = HashSet::with_capacity(N_JOBS);
        let mut async_vecs: HashMap<i64, Vec<f64>> = HashMap::with_capacity(N_JOBS);

        for (i, (srow, arow)) in sync_res["stored"]
            .as_array()
            .unwrap()
            .iter()
            .zip(async_res["stored"].as_array().unwrap().iter())
            .enumerate()
        {
            let scope = match i % 3 {
                0 => "alpha",
                1 => "beta",
                _ => "global",
            };
            let kind = if i % 2 == 0 { "fix" } else { "fact" };
            let vec = if i % 5 == 0 {
                // High cosine against existing unit_with_cosine(0.99) memories -> triggers hints & recurrences.
                unit_with_cosine(0.995)
            } else {
                // Orthogonal axis -> no supersession hit.
                ortho_vec(30 + i)
            };

            let scid = srow["id"].as_i64().unwrap();
            let acid = arow["id"].as_i64().unwrap();
            assert_eq!(
                acid, scid,
                "chunk ids must align between sync and async DBs"
            );

            sync_exclude.insert(scid);
            let idx = sync_stored.len();
            sync_stored.push(json!({"id": scid, "kind": kind, "scope": scope}));
            sync_active.push((idx, scid, scope.to_string()));
            if kind == "fix" {
                sync_fix_sessions.insert(scid, Some(session_labels[i].as_str()));
            }
            sync_vecs.insert(scid, vec.clone());

            async_exclude.insert(acid);
            async_ids.push(acid);
            async_vecs.insert(acid, vec);
        }

        // Synchronous reference path (exact enrichment performed by `post_commit_enrich`).
        for (&cid, vec) in &sync_vecs {
            seed_chunk_vector(&c_sync, &model_id, cid, vec);
        }
        attach_possible_supersedes(
            &c_sync,
            &mut sync_stored,
            &sync_active,
            &sync_exclude,
            std::slice::from_ref(&model_id),
            SUPERSESSION_COSINE_THRESHOLD,
        )
        .unwrap();
        record_fix_recurrences(&mut c_sync, &sync_stored, &sync_fix_sessions);
        let mut sync_hints: HashMap<i64, Vec<Value>> = HashMap::new();
        for row in &sync_stored {
            if let Some(arr) = row["possible_supersedes"].as_array() {
                sync_hints.insert(row["id"].as_i64().unwrap(), arr.clone());
            }
        }
        let sync_recs = recurrence_rows(&c_sync);
        assert!(
            !sync_hints.is_empty(),
            "fixture must exercise supersession hints"
        );
        assert!(
            !sync_recs.is_empty(),
            "fixture must exercise fix recurrences"
        );

        // Async queue path: enqueue 50 jobs and drain them in one zero-sleep pass under `count_allocs`.
        let cfg = AsyncEmbedConfig {
            batch_limit: N_JOBS,
            ..AsyncEmbedConfig::default()
        };
        enqueue_async_embeds(
            &mut c_async,
            &async_ids,
            std::slice::from_ref(&model_id),
            "drain-50-batch",
            &async_exclude,
            cfg,
            1_000,
        )
        .unwrap();

        let mut embed_invocations = 0usize;
        let (drain, total_allocs) = crate::test_alloc::count_allocs(|| {
            drain_async_embed_queue(&mut c_async, cfg, 1_000, |conn, cid, mid| {
                embed_invocations += 1;
                seed_chunk_vector(conn, mid, cid, &async_vecs[&cid]);
                Ok(())
            })
            .unwrap()
        });

        assert_eq!(embed_invocations, N_JOBS);
        assert_eq!(drain.claimed, N_JOBS);
        assert_eq!(drain.completed + drain.dropped, drain.claimed);
        assert_eq!(drain.completed, N_JOBS);
        assert_eq!(drain.dropped, 0);
        assert_eq!(drain.retried, 0);
        assert_eq!(drain.failed, 0);
        assert!(
            pending_embedding_chunks(&c_async, &model_id)
                .unwrap()
                .is_empty()
        );
        let pending_count: i64 = c_async
            .query_row(
                "SELECT count(*) FROM async_embed_queue WHERE status IN ('pending', 'in_progress')",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pending_count, 0);

        // Exact supersession & fix-recurrence parity vs synchronous enrichment.
        assert_eq!(drain.hints_by_chunk, sync_hints);
        assert_eq!(recurrence_rows(&c_async), sync_recs);

        let allocs_per_job = total_allocs / (N_JOBS as u64);
        // Calibrated on 043edd09: 50 jobs = 14,597 total allocs (291 allocs/job).
        assert!(
            allocs_per_job <= 350,
            "drain_async_embed_queue allocs_per_job={allocs_per_job} (total={total_allocs}) exceeded ceiling 350"
        );
    }

    #[test]
    fn pending_count_and_requeue_failed_explain_query_plans() {
        let (_dir, c) = test_db();
        ensure_async_embed_queue(&c).unwrap();

        let explain = |sql: &str, args: &[&dyn rusqlite::ToSql]| -> Vec<String> {
            let mut stmt = c.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
            stmt.query_map(args, |r| r.get::<_, String>(3))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };

        let pending_plan = explain(super::super::async_embed::PENDING_COUNT_SQL, &[&"[\"m1\"]"]);
        assert!(
            pending_plan
                .iter()
                .any(|d| d.contains("async_embed_queue_model_status"))
                && !pending_plan.iter().any(|d| d.contains("source_status")),
            "pending_count must drive from async_embed_queue_model_status without source_status, got: {pending_plan:?}"
        );

        let requeue_plan = explain(
            super::super::async_embed::REQUEUE_FAILED_SQL,
            &[&100i64, &"[\"m1\"]"],
        );
        assert!(
            requeue_plan
                .iter()
                .any(|d| d.contains("CORRELATED SCALAR SUBQUERY"))
                && requeue_plan
                    .iter()
                    .any(|d| d.contains("SEARCH ch USING INTEGER PRIMARY KEY"))
                && !requeue_plan.iter().any(|d| d.contains("source_status")),
            "requeue_failed_for_models must use correlated EXISTS PK lookup without source_status scan, got: {requeue_plan:?}"
        );
    }

    #[test]
    fn has_files_explain_query_plan_uses_range_index_seek() {
        let (_dir, c) = test_db();
        let mut stmt = c
            .prepare("EXPLAIN QUERY PLAN SELECT EXISTS(SELECT 1 FROM sources WHERE path < 'memory:' OR path >= 'memory;')")
            .unwrap();
        let plan: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan.iter().any(|d| d.contains("MULTI-INDEX OR"))
                && !plan.iter().any(|d| d.contains("SCAN sources")),
            "has_files must use MULTI-INDEX OR range seek instead of SCAN sources, got: {plan:?}"
        );
        assert!(!has_files(&c).unwrap());
        c.execute(
            "INSERT INTO sources(root,path,sha256,revision,status,extractor) VALUES('r','src/lib.rs','h',1,'indexed','text')",
            [],
        )
        .unwrap();
        assert!(has_files(&c).unwrap());
    }

    #[test]
    fn write_memory_tx_revision_1_and_revival_clears_stale_side_tables() {
        let (_dir, mut c) = test_db();
        // Revision 1: fresh insert populates chunk, tags, anchors, and handoff context.
        let saved = remember_in_context(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Revival target memory for stale side-table cleanup.",
                "observed_at": "2026-12-20",
                "tags": ["old-tag"],
                "code": ["src/old.rs"]
            }]),
            &[],
            "cli",
            Some("alpha"),
            None,
        )
        .unwrap();
        let chunk_v1 = saved["stored"][0]["id"].as_i64().unwrap();
        let src_id = source_of(&c, chunk_v1);
        let rev1: i64 = c
            .query_row("SELECT revision FROM sources WHERE id=?1", [src_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(rev1, 1);

        // Attach a synthetic stale handoff context row and retire the source so next write revives it (revision > 1).
        c.execute(
            "INSERT OR REPLACE INTO memory_handoff_context(source_id, context) VALUES(?1, 'stale-ctx')",
            [src_id],
        )
        .unwrap();
        c.execute(
            "UPDATE sources SET status='forgotten', revision=revision+1 WHERE id=?1",
            [src_id],
        )
        .unwrap();

        // Revision > 1 revival with new tags and anchors must clear all 4 side tables.
        let revived = remember_in_context(
            &mut c,
            &json!([{
                "kind": "fact",
                "scope": "alpha",
                "text": "Revival target memory for stale side-table cleanup.",
                "observed_at": "2026-12-22",
                "tags": ["new-tag"],
                "code": ["src/new.rs"]
            }]),
            &[],
            "cli",
            Some("alpha"),
            None,
        )
        .unwrap();
        let chunk_v2 = revived["stored"][0]["id"].as_i64().unwrap();
        assert_eq!(source_of(&c, chunk_v2), src_id);
        let rev2: i64 = c
            .query_row("SELECT revision FROM sources WHERE id=?1", [src_id], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(rev2 > 1, "expected revision > 1 on revival, got {rev2}");

        let chunk_count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM chunks WHERE source_id=?1",
                [src_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(chunk_count, 1, "revival must delete old chunk row");

        let tags: Vec<String> = c
            .prepare("SELECT tag FROM memory_tags WHERE source_id=?1 ORDER BY tag")
            .unwrap()
            .query_map([src_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(tags, vec!["new-tag"]);

        let anchors: Vec<String> = c
            .prepare("SELECT anchor FROM memory_anchors WHERE source_id=?1 ORDER BY anchor")
            .unwrap()
            .query_map([src_id], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(anchors, vec!["src/new.rs"]);

        let ctx_count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM memory_handoff_context WHERE source_id=?1",
                [src_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(ctx_count, 0, "revival must clear stale handoff context");
    }

    #[test]
    fn batched_drain_savepoint_isolates_failing_chunk_while_committing_peers() {
        let (_dir, mut c) = test_db();
        let model = "m-sp".to_string();
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            batch_limit: 16,
            ..AsyncEmbedConfig::default()
        };

        let existing_fix = save_one(
            &mut c,
            "Baseline fix for batched savepoint isolation test.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-sp"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        let fix_1 = save_one(
            &mut c,
            "Incoming fix 1 for savepoint isolation.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-ok-1"),
        );
        let fix_2 = save_one(
            &mut c,
            "Incoming fix 2 that fails recurrence trigger.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-fail-2"),
        );
        let fix_3 = save_one(
            &mut c,
            "Incoming fix 3 for savepoint isolation.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-ok-3"),
        );

        let batch_exclude = HashSet::from([fix_1, fix_2, fix_3]);
        enqueue_async_embeds(
            &mut c,
            &[fix_1, fix_2, fix_3],
            std::slice::from_ref(&model),
            "sp-batch",
            &batch_exclude,
            cfg,
            1_000,
        )
        .unwrap();

        // Ensure memory_recurrences exists so we can attach a selective trigger for fix_2 only.
        crate::recurrence::record_recurrence(&mut c, existing_fix, "seed-sp", "seed").unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_only_fix_2_recurrence
             BEFORE INSERT ON memory_recurrences
             WHEN NEW.session_id = 'sess-fail-2'
             BEGIN
                 SELECT RAISE(ABORT, 'simulated fix_2 recurrence failure');
             END;",
        )
        .unwrap();

        let d1 = drain_async_embed_queue(&mut c, cfg, 1_000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d1.claimed, 3);
        assert_eq!(d1.completed, 2);
        assert_eq!(d1.retried, 1);
        assert_eq!(d1.failed, 0);
        assert!(d1.hints_by_chunk.contains_key(&fix_1));
        assert!(!d1.hints_by_chunk.contains_key(&fix_2));
        assert!(d1.hints_by_chunk.contains_key(&fix_3));
        assert!(persisted_async_hints(&c, fix_1).unwrap().is_some());
        assert!(persisted_async_hints(&c, fix_2).unwrap().is_none());
        assert!(persisted_async_hints(&c, fix_3).unwrap().is_some());

        let (st2, err2): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_2],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st2, "pending");
        assert!(
            err2.as_deref()
                .unwrap_or("")
                .contains("simulated fix_2 recurrence failure")
        );

        let recs = recurrence_rows(&c);
        let existing_src = source_of(&c, existing_fix);
        assert!(recs.contains(&(
            existing_src,
            "sess-ok-1".to_string(),
            "possible_supersedes".to_string()
        )));
        assert!(recs.contains(&(
            existing_src,
            "sess-ok-3".to_string(),
            "possible_supersedes".to_string()
        )));
        assert!(!recs.iter().any(|(_, s, _)| s == "sess-fail-2"));

        // Drop trigger and retry fix_2 after backoff.
        c.execute_batch("DROP TRIGGER fail_only_fix_2_recurrence;")
            .unwrap();
        let d2 = drain_async_embed_queue(&mut c, cfg, 1_002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d2.claimed, 1);
        assert_eq!(d2.completed, 1);
        assert_eq!(d2.retried, 0);
        assert!(persisted_async_hints(&c, fix_2).unwrap().is_some());
        assert!(recurrence_rows(&c).contains(&(
            existing_src,
            "sess-fail-2".to_string(),
            "possible_supersedes".to_string()
        )));
    }

    #[test]
    fn reconcile_batch_preserves_per_chunk_self_exclude_so_recovered_peers_hint_each_other() {
        let (_dir, mut c) = test_db();
        let model = "m-rec".to_string();
        let cfg = AsyncEmbedConfig::default();

        let peer_a = save_one(
            &mut c,
            "Recovered peer memory A in scope alpha.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let peer_b = save_one(
            &mut c,
            "Recovered peer memory B in scope alpha.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );

        assert_eq!(
            reconcile_missing_async_embeds(&mut c, std::slice::from_ref(&model), cfg, 500).unwrap(),
            2
        );
        let excl_a: String = c
            .query_row(
                "SELECT exclude_ids_json FROM async_embed_queue WHERE chunk_id=?1",
                [peer_a],
                |r| r.get(0),
            )
            .unwrap();
        let excl_b: String = c
            .query_row(
                "SELECT exclude_ids_json FROM async_embed_queue WHERE chunk_id=?1",
                [peer_b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(excl_a, format!("[{peer_a}]"));
        assert_eq!(excl_b, format!("[{peer_b}]"));

        let drain = drain_async_embed_queue(&mut c, cfg, 501, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(drain.completed, 2);
        let hints_a = persisted_async_hints(&c, peer_a).unwrap().unwrap();
        let hints_b = persisted_async_hints(&c, peer_b).unwrap().unwrap();
        assert!(hints_a.iter().any(|h| h["id"].as_i64() == Some(peer_b)));
        assert!(hints_b.iter().any(|h| h["id"].as_i64() == Some(peer_a)));
    }

    #[test]
    fn enrichment_fault_recurrence_write_retries_and_persists_once() {
        let (_dir, mut c) = test_db();
        let model = "m-rec-fault".to_string();
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            batch_limit: 16,
            ..AsyncEmbedConfig::default()
        };

        let existing_fix = save_one(
            &mut c,
            "Baseline fix for recurrence write fault test.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-rec-fault"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        let incoming_fix = save_one(
            &mut c,
            "Incoming fix that hits recurrence write fault after embedding.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-rec-fault"),
        );
        enqueue_async_embeds(
            &mut c,
            &[incoming_fix],
            std::slice::from_ref(&model),
            "rec-fault-batch",
            &HashSet::from([incoming_fix]),
            cfg,
            1_000,
        )
        .unwrap();

        // Create memory_recurrences and inject a write failure AFTER vector creation.
        crate::recurrence::record_recurrence(&mut c, existing_fix, "seed-rec-fault", "seed")
            .unwrap();
        c.execute_batch(
            "CREATE TRIGGER fail_recurrence_write
             BEFORE INSERT ON memory_recurrences
             WHEN NEW.session_id = 'sess-rec-fault'
             BEGIN
                 SELECT RAISE(ABORT, 'injected recurrence write error');
             END;",
        )
        .unwrap();

        let d1 = drain_async_embed_queue(&mut c, cfg, 1_000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d1.claimed, 1);
        assert_eq!(d1.completed, 0);
        assert_eq!(d1.retried, 1);
        assert_eq!(d1.failed, 0);
        assert!(d1.hints_by_chunk.is_empty());
        assert_eq!(d1.recurrences_recorded, 0);

        // Vector exists, yet job must NOT be completed and hints/recurrences must not be persisted.
        let vec_count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM embeddings WHERE model = ?1 AND kind = 'chunk' AND id = ?2",
                params![model, incoming_fix],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vec_count, 1);
        let (status, attempts, last_error): (String, i64, Option<String>) = c
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [incoming_fix],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(attempts, 1);
        assert!(
            last_error
                .as_deref()
                .unwrap_or("")
                .contains("injected recurrence write error")
        );
        assert!(persisted_async_hints(&c, incoming_fix).unwrap().is_none());
        let existing_src = source_of(&c, existing_fix);
        assert!(
            !recurrence_rows(&c)
                .iter()
                .any(|(src, sess, _)| *src == existing_src && sess == "sess-rec-fault")
        );

        // Clear fault and drain after backoff: enrichment succeeds and persists exactly once.
        c.execute_batch("DROP TRIGGER fail_recurrence_write;")
            .unwrap();
        let d2 = drain_async_embed_queue(&mut c, cfg, 1_002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d2.claimed, 1);
        assert_eq!(d2.completed, 1);
        assert_eq!(d2.retried, 0);
        assert_eq!(d2.recurrences_recorded, 1);
        let hints = persisted_async_hints(&c, incoming_fix).unwrap().unwrap();
        assert!(hints.iter().any(|h| h["id"].as_i64() == Some(existing_fix)));
        let matching_recs: Vec<_> = recurrence_rows(&c)
            .into_iter()
            .filter(|(src, sess, sig)| {
                *src == existing_src && sess == "sess-rec-fault" && sig == "possible_supersedes"
            })
            .collect();
        assert_eq!(matching_recs.len(), 1);

        // Subsequent drain is a no-op and keeps recurrence count at 1.
        let d3 = drain_async_embed_queue(&mut c, cfg, 1_010, |_, _, _| Ok(())).unwrap();
        assert_eq!(d3.claimed, 0);
        let matching_recs_after: Vec<_> = recurrence_rows(&c)
            .into_iter()
            .filter(|(src, sess, _)| *src == existing_src && sess == "sess-rec-fault")
            .collect();
        assert_eq!(matching_recs_after.len(), 1);
    }

    #[test]
    fn enrichment_fault_possible_supersedes_read_retries_and_persists_once() {
        let (_dir, mut c) = test_db();
        let model = "m-read-fault".to_string();
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            batch_limit: 16,
            ..AsyncEmbedConfig::default()
        };

        let existing_fix = save_one(
            &mut c,
            "Baseline fix for read-side enrichment fault test.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-read-fault"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        let incoming_fix = save_one(
            &mut c,
            "Incoming fix hitting possible_supersedes read error after vector creation.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-read-fault"),
        );
        enqueue_async_embeds(
            &mut c,
            &[incoming_fix],
            std::slice::from_ref(&model),
            "read-fault-batch",
            &HashSet::from([incoming_fix]),
            cfg,
            2_000,
        )
        .unwrap();

        // Inject a read-side failure in `possible_supersedes_inner` (`same_scope_candidates` queries
        // `memory_tags` when the table exists; missing columns make SQLite return an error).
        c.execute_batch(
            "DROP TABLE IF EXISTS memory_tags; CREATE TABLE memory_tags(broken INTEGER);",
        )
        .unwrap();

        let d1 = drain_async_embed_queue(&mut c, cfg, 2_000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d1.claimed, 1);
        assert_eq!(d1.completed, 0);
        assert_eq!(d1.retried, 1);
        assert_eq!(d1.failed, 0);
        assert!(d1.hints_by_chunk.is_empty());
        assert_eq!(d1.recurrences_recorded, 0);

        let vec_count: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM embeddings WHERE model = ?1 AND kind = 'chunk' AND id = ?2",
                params![model, incoming_fix],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(vec_count, 1);
        let (status, attempts, last_error): (String, i64, Option<String>) = c
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [incoming_fix],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert_eq!(attempts, 1);
        assert!(last_error.is_some());
        assert!(persisted_async_hints(&c, incoming_fix).unwrap().is_none());
        assert!(recurrence_rows(&c).is_empty());

        // Clear read-side fault and retry: job completes and persists hints + recurrence once.
        c.execute_batch("DROP TABLE memory_tags;").unwrap();
        let d2 = drain_async_embed_queue(&mut c, cfg, 2_002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d2.claimed, 1);
        assert_eq!(d2.completed, 1);
        assert_eq!(d2.retried, 0);
        assert_eq!(d2.recurrences_recorded, 1);
        let hints = persisted_async_hints(&c, incoming_fix).unwrap().unwrap();
        assert!(hints.iter().any(|h| h["id"].as_i64() == Some(existing_fix)));
        let existing_src = source_of(&c, existing_fix);
        assert_eq!(
            recurrence_rows(&c),
            vec![(
                existing_src,
                "sess-read-fault".to_string(),
                "possible_supersedes".to_string()
            )]
        );
    }

    #[test]
    fn enrichment_fault_malformed_exclude_ids_json_does_not_mark_completed() {
        let (_dir, mut c) = test_db();
        let model = "m-excl-fault".to_string();
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            batch_limit: 16,
            ..AsyncEmbedConfig::default()
        };

        let existing_fix = save_one(
            &mut c,
            "Baseline fix for malformed exclude_ids_json test.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-excl"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        let incoming_fix = save_one(
            &mut c,
            "Incoming fix with malformed exclude_ids_json.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-excl"),
        );
        enqueue_async_embeds(
            &mut c,
            &[incoming_fix],
            std::slice::from_ref(&model),
            "excl-fault-batch",
            &HashSet::from([incoming_fix]),
            cfg,
            3_000,
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET exclude_ids_json = '{not-an-array' WHERE chunk_id = ?1",
            [incoming_fix],
        )
        .unwrap();

        let d1 = drain_async_embed_queue(&mut c, cfg, 3_000, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d1.claimed, 1);
        assert_eq!(d1.completed, 0);
        assert_eq!(d1.retried, 1);
        assert!(persisted_async_hints(&c, incoming_fix).unwrap().is_none());
        let (status, last_error): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [incoming_fix],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(status, "pending");
        assert!(
            last_error
                .as_deref()
                .unwrap_or("")
                .contains("invalid exclude_ids_json")
        );

        // Repair exclude_ids_json and retry.
        c.execute(
            "UPDATE async_embed_queue SET exclude_ids_json = ?2 WHERE chunk_id = ?1",
            params![incoming_fix, format!("[{incoming_fix}]")],
        )
        .unwrap();
        let d2 = drain_async_embed_queue(&mut c, cfg, 3_002, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d2.claimed, 1);
        assert_eq!(d2.completed, 1);
        assert_eq!(d2.recurrences_recorded, 1);
        assert!(persisted_async_hints(&c, incoming_fix).unwrap().is_some());
    }

    #[test]
    fn enrichment_fault_multimodel_sibling_backfill_rolls_back_and_recovers_once() {
        let (_dir, mut c) = test_db();
        let models = vec!["m-sib-1".to_string(), "m-sib-2".to_string()];
        let cfg = AsyncEmbedConfig {
            max_attempts: 3,
            base_backoff_secs: 2,
            max_backoff_secs: 60,
            batch_limit: 16,
            ..AsyncEmbedConfig::default()
        };

        let existing_fix = save_one(
            &mut c,
            "Baseline fix for multi-model sibling backfill fault.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("seed-sib"),
        );
        for m in &models {
            seed_chunk_vector(&c, m, existing_fix, &unit_with_cosine(1.0));
        }

        let incoming_fix = save_one(
            &mut c,
            "Incoming fix with two models testing sibling backfill rollback.",
            "fix",
            "alpha",
            "2026-12-22",
            Some("sess-sib"),
        );
        enqueue_async_embeds(
            &mut c,
            &[incoming_fix],
            &models,
            "sib-batch",
            &HashSet::from([incoming_fix]),
            cfg,
            4_000,
        )
        .unwrap();

        // Drain first model only.
        let d_first = drain_async_embed_queue_for_models(
            &mut c,
            Some(&["m-sib-1"]),
            cfg,
            4_000,
            |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(d_first.completed, 1);
        assert!(d_first.hints_by_chunk.is_empty());

        // Inject failure on the sibling hints_json backfill UPDATE for m-sib-1.
        c.execute_batch(
            "CREATE TRIGGER fail_sibling_hints_backfill
             BEFORE UPDATE OF hints_json ON async_embed_queue
             WHEN OLD.model_identity = 'm-sib-1' AND NEW.hints_json IS NOT NULL
             BEGIN
                 SELECT RAISE(ABORT, 'injected sibling backfill error');
             END;",
        )
        .unwrap();

        let d_fail = drain_async_embed_queue_for_models(
            &mut c,
            Some(&["m-sib-2"]),
            cfg,
            4_000,
            |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(d_fail.claimed, 1);
        assert_eq!(d_fail.completed, 0);
        assert_eq!(d_fail.retried, 1);
        assert_eq!(d_fail.recurrences_recorded, 0);
        // Savepoint rolled back both m-sib-2 completion and recurrence insert.
        let (st2, err2): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1 AND model_identity = 'm-sib-2'",
                [incoming_fix],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st2, "pending");
        assert!(
            err2.as_deref()
                .unwrap_or("")
                .contains("injected sibling backfill error")
        );
        assert!(persisted_async_hints(&c, incoming_fix).unwrap().is_none());
        assert!(recurrence_rows(&c).is_empty());

        // Drop trigger and retry m-sib-2: both siblings get hints_json and recurrence persists once.
        c.execute_batch("DROP TRIGGER fail_sibling_hints_backfill;")
            .unwrap();
        let d_ok = drain_async_embed_queue_for_models(
            &mut c,
            Some(&["m-sib-2"]),
            cfg,
            4_002,
            |conn, id, mid| {
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(d_ok.claimed, 1);
        assert_eq!(d_ok.completed, 1);
        assert_eq!(d_ok.recurrences_recorded, 1);
        let hints_both: Vec<Option<String>> = c
            .prepare(
                "SELECT hints_json FROM async_embed_queue WHERE chunk_id = ?1 ORDER BY model_identity",
            )
            .unwrap()
            .query_map([incoming_fix], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(hints_both.len(), 2);
        assert!(hints_both.iter().all(Option::is_some));
        let existing_src = source_of(&c, existing_fix);
        assert_eq!(
            recurrence_rows(&c),
            vec![(
                existing_src,
                "sess-sib".to_string(),
                "possible_supersedes".to_string()
            )]
        );
    }

    #[test]
    fn model_scoped_claim_drains_configured_model_and_preserves_unconfigured() {
        let (dir, mut c) = test_db();
        let (model_a_dir, model_a_id) = write_dummy_model(dir.path(), "configured-a");
        let (_model_b_dir, model_b_id) = write_dummy_model(dir.path(), "explicit-b");
        assert_ne!(model_a_id, model_b_id);

        let chunk_a = save_one(
            &mut c,
            "Memory saved with configured model A.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let chunk_b = save_one(
            &mut c,
            "Memory saved with explicit model B absent from drainer list.",
            "fact",
            "alpha",
            "2026-12-22",
            None,
        );
        let cfg = AsyncEmbedConfig::default();
        enqueue_async_embeds(
            &mut c,
            &[chunk_a],
            std::slice::from_ref(&model_a_id),
            "batch-a",
            &HashSet::from([chunk_a]),
            cfg,
            1_000,
        )
        .unwrap();
        enqueue_async_embeds(
            &mut c,
            &[chunk_b],
            std::slice::from_ref(&model_b_id),
            "batch-b",
            &HashSet::from([chunk_b]),
            cfg,
            1_000,
        )
        .unwrap();

        // Empty resolved model list must claim and burn nothing.
        let empty = drain_async_embed_queue_with_resolved_models(&mut c, &[], cfg, 1_000).unwrap();
        assert_eq!(empty.claimed, 0);
        assert_eq!(empty.failed, 0);
        assert_eq!(empty.retried, 0);

        assert!(has_pending_async_embeds_for_models(&c, &[model_a_id.as_str()]).unwrap());
        assert!(has_pending_async_embeds_for_models(&c, &[model_b_id.as_str()]).unwrap());
        assert!(!has_pending_async_embeds_for_models(&c, &[]).unwrap());
        assert!(!has_failed_async_embeds_for_models(&c, &[model_a_id.as_str()]).unwrap());
        assert_eq!(
            next_async_embed_wake_at_for_models(&c, &[model_a_id.as_str()], 300).unwrap(),
            Some(0)
        );
        assert_eq!(
            next_async_embed_wake_at_for_models(&c, &[], 300).unwrap(),
            None
        );

        // Drain only model A: model A completes while model B remains pending with attempts == 0.
        let d_a = drain_async_embed_queue_for_models(
            &mut c,
            Some(&[model_a_id.as_str()]),
            cfg,
            1_000,
            |conn, id, mid| {
                assert_eq!(mid, model_a_id);
                seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(d_a.claimed, 1);
        assert_eq!(d_a.completed, 1);
        assert_eq!(d_a.retried, 0);
        assert_eq!(d_a.failed, 0);

        let (st_a, att_a): (String, i64) = c
            .query_row(
                "SELECT status, attempts FROM async_embed_queue WHERE chunk_id = ?1 AND model_identity = ?2",
                params![chunk_a, model_a_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((st_a.as_str(), att_a), ("completed", 1));

        let (st_b, att_b, err_b): (String, i64, Option<String>) = c
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE chunk_id = ?1 AND model_identity = ?2",
                params![chunk_b, model_b_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((st_b.as_str(), att_b, err_b), ("pending", 0, None));

        // Scoped checks for model A now report idle (no spin), while model B still reports pending.
        assert!(!has_pending_async_embeds_for_models(&c, &[model_a_id.as_str()]).unwrap());
        assert_eq!(
            next_async_embed_wake_at_for_models(&c, &[model_a_id.as_str()], 300).unwrap(),
            None
        );
        assert!(has_pending_async_embeds_for_models(&c, &[model_b_id.as_str()]).unwrap());
        assert_eq!(
            next_async_embed_wake_at_for_models(&c, &[model_b_id.as_str()], 300).unwrap(),
            Some(0)
        );

        // Even calling `drain_async_embed_queue_with_resolved_models` with only model A
        // must never claim or burn model B's pending job.
        let resolved_a = vec![(model_a_id.clone(), model_a_dir)];
        let d_res =
            drain_async_embed_queue_with_resolved_models(&mut c, &resolved_a, cfg, 1_005).unwrap();
        // chunk_b lacks a model_a vector so reconcile enqueues chunk_b for model_a and attempts it,
        // but model_b's own job must remain untouched at pending / attempts = 0!
        let _ = d_res;
        let (st_b2, att_b2, err_b2): (String, i64, Option<String>) = c
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE chunk_id = ?1 AND model_identity = ?2",
                params![chunk_b, model_b_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((st_b2.as_str(), att_b2, err_b2), ("pending", 0, None));

        // Scoped failed-row checks distinguish per-model failures.
        c.execute(
            "UPDATE async_embed_queue SET status = 'failed' WHERE chunk_id = ?1 AND model_identity = ?2",
            params![chunk_b, model_b_id],
        )
        .unwrap();
        assert!(!has_failed_async_embeds_for_models(&c, &[model_a_id.as_str()]).unwrap());
        assert!(has_failed_async_embeds_for_models(&c, &[model_b_id.as_str()]).unwrap());
        assert!(!has_failed_async_embeds_for_models(&c, &[]).unwrap());
    }

    #[test]
    fn prune_terminal_async_embed_jobs_enforces_ttl_limit_and_preserves_active_and_recent() {
        let dir = tempfile::tempdir().unwrap();
        let mut c = footnote_search::store::open(&dir.path().join("prune.db"), true).unwrap();
        ensure_async_embed_queue(&c).unwrap();
        let now = 2_000_000_i64;
        let old = now - ASYNC_EMBED_TERMINAL_RETENTION_SECS - 10;
        let recent = now - 60;

        let insert = |cid: i64, status: &str, updated_at: i64, hints: Option<&str>| {
            c.execute(
                "INSERT INTO async_embed_queue(
                    chunk_id, source_id, model_identity, batch_id, exclude_ids_json,
                    status, attempts, max_attempts, next_retry_at, hints_json,
                    created_at, updated_at, started_at
                 ) VALUES(?1, ?1, 'm1', 'b1', '[]', ?2, 1, 3, 0, ?3, ?4, ?4, NULL)",
                params![cid, status, hints, updated_at],
            )
            .unwrap();
        };
        insert(1, "completed", old, Some(r#"[{"id":99}]"#));
        insert(2, "failed", old + 1, None);
        insert(3, "cancelled", old + 2, None);
        insert(4, "dropped", old + 3, None);
        insert(5, "pending", old, None);
        insert(6, "in_progress", old, None);
        insert(7, "completed", recent, Some(r#"[{"id":42}]"#));

        // Respect batch limit of 2 oldest expired terminal rows.
        assert_eq!(
            prune_terminal_async_embed_jobs(&mut c, now, ASYNC_EMBED_TERMINAL_RETENTION_SECS, 2)
                .unwrap(),
            2
        );
        // Remaining 2 expired terminal rows are pruned automatically on an empty drain.
        let cfg = AsyncEmbedConfig::default();
        let drained = drain_async_embed_queue_for_models(
            &mut c,
            Some(&["no-matching-model"]),
            cfg,
            now,
            |_c, _id, _mid| Ok(()),
        )
        .unwrap();
        assert_eq!(drained.claimed, 0);

        let remaining: Vec<(i64, String)> = c
            .prepare("SELECT chunk_id, status FROM async_embed_queue ORDER BY chunk_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            remaining,
            vec![
                (5, "pending".to_string()),
                (6, "in_progress".to_string()),
                (7, "completed".to_string()),
            ]
        );
        assert!(persisted_async_hints(&c, 7).unwrap().is_some());
    }

    #[test]
    fn cancelled_mid_embed_does_not_overwrite_status_or_record_side_effects() {
        let (_dir, mut c) = test_db();
        let cfg = AsyncEmbedConfig::default();
        let model = "model-cancel-1185".to_string();

        // Sub-case A: cancelled mid-embed before Ok(()) completion.
        let existing_fix = save_one(
            &mut c,
            "Prior cache invalidation fix cobalt1185a.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("s-old-1185a"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));
        let fix_ok = save_one(
            &mut c,
            "New cache invalidation fix cobalt1185a.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-ok-1185a"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_ok],
            std::slice::from_ref(&model),
            "b-cancel-ok",
            &HashSet::from([fix_ok]),
            cfg,
            100,
        )
        .unwrap();
        let d_ok = drain_async_embed_queue(&mut c, cfg, 100, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            cancel_for_chunks(conn, &[id], 101).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(d_ok.completed, 0);
        assert_eq!(d_ok.dropped, 0);
        assert!(d_ok.hints_by_chunk.is_empty());
        assert_eq!(d_ok.recurrences_recorded, 0);
        let (st_ok, err_ok): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_ok],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st_ok, "cancelled");
        assert_eq!(err_ok.as_deref(), Some("cancelled"));
        assert!(persisted_async_hints(&c, fix_ok).unwrap().is_none());
        assert!(recurrence_rows(&c).is_empty());

        // Sub-case B: cancelled mid-embed before Err(...) failure.
        let fix_err = save_one(
            &mut c,
            "Failing fix cobalt1185b.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-err-1185b"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_err],
            std::slice::from_ref(&model),
            "b-cancel-err",
            &HashSet::from([fix_err]),
            cfg,
            200,
        )
        .unwrap();
        let d_err = drain_async_embed_queue(&mut c, cfg, 200, |conn, id, _| {
            cancel_for_chunks(conn, &[id], 201).unwrap();
            Err(anyhow::anyhow!("late embed failure"))
        })
        .unwrap();
        assert_eq!(d_err.retried, 0);
        assert_eq!(d_err.failed, 0);
        let (st_err, err_err): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_err],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st_err, "cancelled");
        assert_eq!(err_err.as_deref(), Some("cancelled"));

        // Sub-case C: source retired + job cancelled mid-embed does not turn into dropped.
        let fix_drop = save_one(
            &mut c,
            "Forgotten fix cobalt1185c.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-drop-1185c"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_drop],
            std::slice::from_ref(&model),
            "b-cancel-drop",
            &HashSet::from([fix_drop]),
            cfg,
            300,
        )
        .unwrap();
        let d_drop = drain_async_embed_queue(&mut c, cfg, 300, |conn, id, _| {
            forget(conn, id).unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(d_drop.dropped, 0);
        assert_eq!(d_drop.completed, 0);
        let st_drop: String = c
            .query_row(
                "SELECT status FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_drop],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st_drop, "cancelled");
    }

    #[test]
    fn reclaimed_job_with_incremented_attempts_is_not_overwritten_on_finish() {
        let (_dir, mut c) = test_db();
        let cfg = AsyncEmbedConfig::default();
        let model = "model-reclaim-1185".to_string();

        let existing_fix = save_one(
            &mut c,
            "Prior reclaim fix amber1185.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("s-old-reclaim"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));

        // Sub-case A: reclaimed with incremented attempts before completion.
        let fix_ok = save_one(
            &mut c,
            "New reclaim fix amber1185a.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-ok-reclaim"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_ok],
            std::slice::from_ref(&model),
            "b-reclaim-ok",
            &HashSet::from([fix_ok]),
            cfg,
            100,
        )
        .unwrap();
        let d_ok = drain_async_embed_queue(&mut c, cfg, 100, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            conn.execute(
                "UPDATE async_embed_queue SET status = 'in_progress', attempts = attempts + 1, started_at = 150 WHERE chunk_id = ?1",
                [id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(d_ok.completed, 0);
        assert!(d_ok.hints_by_chunk.is_empty());
        assert_eq!(d_ok.recurrences_recorded, 0);
        let (st_ok, att_ok): (String, i64) = c
            .query_row(
                "SELECT status, attempts FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_ok],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st_ok, "in_progress");
        assert_eq!(att_ok, 2);
        assert!(persisted_async_hints(&c, fix_ok).unwrap().is_none());
        assert!(recurrence_rows(&c).is_empty());

        // Sub-case B: reclaimed with incremented attempts before failure.
        let fix_err = save_one(
            &mut c,
            "New reclaim fix amber1185b.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-err-reclaim"),
        );
        enqueue_async_embeds(
            &mut c,
            &[fix_err],
            std::slice::from_ref(&model),
            "b-reclaim-err",
            &HashSet::from([fix_err]),
            cfg,
            200,
        )
        .unwrap();
        let d_err = drain_async_embed_queue(&mut c, cfg, 200, |conn, id, _| {
            conn.execute(
                "UPDATE async_embed_queue SET status = 'in_progress', attempts = attempts + 1, started_at = 250 WHERE chunk_id = ?1",
                [id],
            )
            .unwrap();
            Err(anyhow::anyhow!("stale worker error"))
        })
        .unwrap();
        assert_eq!(d_err.retried, 0);
        assert_eq!(d_err.failed, 0);
        let (st_err, att_err, err_err): (String, i64, Option<String>) = c
            .query_row(
                "SELECT status, attempts, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_err],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(st_err, "in_progress");
        assert_eq!(att_err, 2);
        assert!(err_err.is_none());

        // Sub-case C: reclaimed with incremented attempts before post-embed drop.
        let fix_drop = save_one(
            &mut c,
            "New reclaim fix amber1185c.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-drop-reclaim"),
        );
        let drop_src = source_of(&c, fix_drop);
        enqueue_async_embeds(
            &mut c,
            &[fix_drop],
            std::slice::from_ref(&model),
            "b-reclaim-drop",
            &HashSet::from([fix_drop]),
            cfg,
            300,
        )
        .unwrap();
        let d_drop = drain_async_embed_queue(&mut c, cfg, 300, |conn, id, _| {
            conn.execute(
                "UPDATE sources SET status = 'deleted' WHERE id = ?1",
                [drop_src],
            )
            .unwrap();
            conn.execute(
                "UPDATE async_embed_queue SET status = 'in_progress', attempts = attempts + 1, started_at = 350 WHERE chunk_id = ?1",
                [id],
            )
            .unwrap();
            Ok(())
        })
        .unwrap();
        assert_eq!(d_drop.dropped, 0);
        assert_eq!(d_drop.completed, 0);
        let (st_drop, att_drop): (String, i64) = c
            .query_row(
                "SELECT status, attempts FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_drop],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st_drop, "in_progress");
        assert_eq!(att_drop, 2);
    }

    #[test]
    fn completion_rolls_back_and_drops_if_source_retired_in_savepoint() {
        let (_dir, mut c) = test_db();
        let cfg = AsyncEmbedConfig::default();
        let model = "model-retire-sp-1185".to_string();

        let existing_fix = save_one(
            &mut c,
            "Prior retire-sp fix beryl1185.",
            "fix",
            "alpha",
            "2026-12-20",
            Some("s-old-retire-sp"),
        );
        seed_chunk_vector(&c, &model, existing_fix, &unit_with_cosine(1.0));
        let fix_id = save_one(
            &mut c,
            "New retire-sp fix beryl1185.",
            "fix",
            "alpha",
            "2026-12-21",
            Some("s-new-retire-sp"),
        );
        let fix_src = source_of(&c, fix_id);
        enqueue_async_embeds(
            &mut c,
            &[fix_id],
            std::slice::from_ref(&model),
            "b-retire-sp",
            &HashSet::from([fix_id]),
            cfg,
            400,
        )
        .unwrap();
        c.execute_batch(&format!(
            "CREATE TRIGGER retire_source_on_complete
             AFTER UPDATE OF status ON async_embed_queue
             WHEN NEW.status = 'completed' AND NEW.chunk_id = {fix_id}
             BEGIN
                 UPDATE sources SET status = 'deleted' WHERE id = {fix_src};
             END;"
        ))
        .unwrap();

        let d = drain_async_embed_queue(&mut c, cfg, 400, |conn, id, mid| {
            seed_chunk_vector(conn, mid, id, &unit_with_cosine(1.0));
            Ok(())
        })
        .unwrap();
        assert_eq!(d.completed, 0);
        assert_eq!(d.dropped, 1);
        assert!(d.hints_by_chunk.is_empty());
        assert_eq!(d.recurrences_recorded, 0);
        let (st, err): (String, Option<String>) = c
            .query_row(
                "SELECT status, last_error FROM async_embed_queue WHERE chunk_id = ?1",
                [fix_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(st, "dropped");
        assert_eq!(err.as_deref(), Some("source_inactive_after_embed"));
        assert!(persisted_async_hints(&c, fix_id).unwrap().is_none());
        assert!(recurrence_rows(&c).is_empty());
    }

    #[test]
    fn restore_clears_completed_cancelled_dropped_rows_including_undone_merge() {
        let (_dir, mut c) = test_db();
        let cfg = AsyncEmbedConfig::default();
        let models = vec![
            "m-completed".to_string(),
            "m-cancelled".to_string(),
            "m-dropped".to_string(),
        ];

        // Sub-case A: forget then restore clears completed, cancelled, and dropped rows.
        let id = save_one(
            &mut c,
            "Restorable memory jade1185.",
            "fact",
            "alpha",
            "2026-12-20",
            Some("s-restore-1185"),
        );
        enqueue_async_embeds(
            &mut c,
            &[id],
            &models,
            "b-restore-a",
            &HashSet::new(),
            cfg,
            100,
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'completed' WHERE chunk_id = ?1 AND model_identity = 'm-completed'",
            [id],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'cancelled' WHERE chunk_id = ?1 AND model_identity = 'm-cancelled'",
            [id],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'dropped' WHERE chunk_id = ?1 AND model_identity = 'm-dropped'",
            [id],
        )
        .unwrap();
        // Also ensure a `failed` row for another model is NOT deleted by restore.
        let fail_model = "m-failed".to_string();
        enqueue_async_embeds(
            &mut c,
            &[id],
            std::slice::from_ref(&fail_model),
            "b-restore-fail",
            &HashSet::new(),
            cfg,
            100,
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'failed' WHERE chunk_id = ?1 AND model_identity = 'm-failed'",
            [id],
        )
        .unwrap();

        forget(&mut c, id).unwrap();
        restore(&mut c, id).unwrap();

        let remaining_a: Vec<(String, String)> = c
            .prepare("SELECT model_identity, status FROM async_embed_queue WHERE chunk_id = ?1 ORDER BY model_identity")
            .unwrap()
            .query_map([id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            remaining_a,
            vec![("m-failed".to_string(), "failed".to_string())]
        );

        let re_enqueued_a = reconcile_missing_async_embeds(&mut c, &models, cfg, 200).unwrap();
        assert_eq!(re_enqueued_a, 3);

        // Sub-case B: undone merge restore clears rows for every restored chunk.
        let a = save_one(
            &mut c,
            "Merge source A opal1185.",
            "fact",
            "alpha",
            "2026-12-20",
            Some("s-merge-a"),
        );
        let b = save_one(
            &mut c,
            "Merge source B opal1185.",
            "fact",
            "alpha",
            "2026-12-20",
            Some("s-merge-b"),
        );
        let merged = save_one(
            &mut c,
            "Merged memory opal1185.",
            "fact",
            "alpha",
            "2026-12-21",
            Some("s-merge-m"),
        );
        let src_a = source_of(&c, a);
        let src_b = source_of(&c, b);
        let src_m = source_of(&c, merged);
        c.execute_batch(
            "CREATE TABLE IF NOT EXISTS memory_merges(
                merged_id INTEGER NOT NULL REFERENCES sources(id),
                source_id INTEGER NOT NULL REFERENCES sources(id),
                merged_at TEXT NOT NULL,
                PRIMARY KEY(merged_id, source_id)
             ) WITHOUT ROWID;
             CREATE INDEX IF NOT EXISTS memory_merges_by_source ON memory_merges(source_id);",
        )
        .unwrap();
        c.execute(
            "INSERT INTO memory_merges(merged_id, source_id, merged_at) VALUES(?1, ?2, '2026-12-21'), (?1, ?3, '2026-12-21')",
            params![src_m, src_a, src_b],
        )
        .unwrap();
        enqueue_async_embeds(
            &mut c,
            &[a, b],
            &models,
            "b-merge",
            &HashSet::new(),
            cfg,
            300,
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'completed' WHERE chunk_id IN (?1, ?2) AND model_identity = 'm-completed'",
            params![a, b],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'cancelled' WHERE chunk_id IN (?1, ?2) AND model_identity = 'm-cancelled'",
            params![a, b],
        )
        .unwrap();
        c.execute(
            "UPDATE async_embed_queue SET status = 'dropped' WHERE chunk_id IN (?1, ?2) AND model_identity = 'm-dropped'",
            params![a, b],
        )
        .unwrap();
        c.execute(
            "UPDATE sources SET status = 'superseded' WHERE id IN (?1, ?2)",
            params![src_a, src_b],
        )
        .unwrap();

        let report = restore(&mut c, a).unwrap();
        assert_eq!(report["also_restored"], json!([b]));
        assert_eq!(report["undid_merge"], json!([merged]));

        let left_ab: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM async_embed_queue WHERE chunk_id IN (?1, ?2)",
                params![a, b],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left_ab, 0);

        let re_enqueued_b = reconcile_missing_async_embeds(&mut c, &models, cfg, 400).unwrap();
        assert_eq!(re_enqueued_b, 6);
    }
}

#[test]
fn approving_pending_does_not_supersede_deleted_memory() {
    use super::*;
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    let old = remember(&mut c, &json!([{
        "kind": "preference", "scope": "global", "text": "Prefer original setting.", "observed_at": "2026-01-01"
    }]), &[], "cli").unwrap()["stored"][0]["id"].as_i64().unwrap();
    let pending = remember(&mut c, &json!([{
        "kind": "preference", "scope": "global", "text": "Prefer different setting.", "observed_at": "2026-01-02", "supersedes": old
    }]), &[], "mcp").unwrap()["stored"][0]["id"].as_i64().unwrap();
    let source = |c: &Connection, id| {
        c.query_row("SELECT source_id FROM chunks WHERE id=?1", [id], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    assert_eq!(source_status(&c, source(&c, pending)).unwrap(), "pending");
    forget(&mut c, old).unwrap();
    restore(&mut c, pending).unwrap();
    assert_eq!(source_status(&c, source(&c, old)).unwrap(), "deleted");
    assert_eq!(source_status(&c, source(&c, pending)).unwrap(), "indexed");
}

#[test]
fn pending_revival_rejected_keeps_incoming_supersedes() {
    use super::*;
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    let source = |c: &Connection, id| {
        c.query_row("SELECT source_id FROM chunks WHERE id=?1", [id], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let supersedes_of = |c: &Connection, src| -> Option<i64> {
        c.query_row(
            "SELECT supersedes FROM memories WHERE source_id=?1",
            [src],
            |r| r.get(0),
        )
        .unwrap()
    };
    let old = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer terse build logs.",
            "observed_at": "2026-01-01"
        }]),
        &[],
        "cli",
    )
    .unwrap()["stored"][0]["id"]
        .as_i64()
        .unwrap();
    let old_src = source(&c, old);
    let new = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer verbose build logs.",
            "observed_at": "2026-01-02",
            "supersedes": old
        }]),
        &[],
        "cli",
    )
    .unwrap()["stored"][0]["id"]
        .as_i64()
        .unwrap();
    let new_src = source(&c, new);
    assert_eq!(source_status(&c, old_src).unwrap(), "superseded");
    assert_eq!(supersedes_of(&c, new_src), Some(old_src));

    // Reviving the same global preference via MCP queues it for review instead of making it live.
    let revived = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer terse build logs.",
            "observed_at": "2026-01-03"
        }]),
        &[],
        "mcp",
    )
    .unwrap();
    let revived_id = revived["stored"][0]["id"].as_i64().unwrap();
    assert_eq!(revived["stored"][0]["pending_review"], true, "{revived}");
    assert_eq!(source(&c, revived_id), old_src);
    assert_eq!(source_status(&c, old_src).unwrap(), "pending");
    assert_eq!(
        supersedes_of(&c, new_src),
        Some(old_src),
        "incoming supersedes must survive while revival is pending review"
    );

    // Rejecting the pending revival leaves the replacement's supersedes link intact.
    forget(&mut c, revived_id).unwrap();
    assert_eq!(source_status(&c, old_src).unwrap(), "deleted");
    assert_eq!(source_status(&c, new_src).unwrap(), "indexed");
    assert_eq!(supersedes_of(&c, new_src), Some(old_src));
}

#[test]
fn pending_revival_approved_clears_incoming_supersedes() {
    use super::*;
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    let source = |c: &Connection, id| {
        c.query_row("SELECT source_id FROM chunks WHERE id=?1", [id], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap()
    };
    let supersedes_of = |c: &Connection, src| -> Option<i64> {
        c.query_row(
            "SELECT supersedes FROM memories WHERE source_id=?1",
            [src],
            |r| r.get(0),
        )
        .unwrap()
    };
    let old = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer flat test layouts.",
            "observed_at": "2026-01-01"
        }]),
        &[],
        "cli",
    )
    .unwrap()["stored"][0]["id"]
        .as_i64()
        .unwrap();
    let old_src = source(&c, old);
    let new = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer nested test layouts.",
            "observed_at": "2026-01-02",
            "supersedes": old
        }]),
        &[],
        "cli",
    )
    .unwrap()["stored"][0]["id"]
        .as_i64()
        .unwrap();
    let new_src = source(&c, new);
    assert_eq!(source_status(&c, old_src).unwrap(), "superseded");
    assert_eq!(supersedes_of(&c, new_src), Some(old_src));

    let revived = remember(
        &mut c,
        &json!([{
            "kind": "preference",
            "scope": "global",
            "text": "Prefer flat test layouts.",
            "observed_at": "2026-01-03"
        }]),
        &[],
        "mcp",
    )
    .unwrap();
    let revived_id = revived["stored"][0]["id"].as_i64().unwrap();
    assert_eq!(revived["stored"][0]["pending_review"], true, "{revived}");
    assert_eq!(source_status(&c, old_src).unwrap(), "pending");
    assert_eq!(
        supersedes_of(&c, new_src),
        Some(old_src),
        "incoming supersedes must stay intact until revival is approved"
    );

    // Approving the pending revival makes it live and clears the incoming supersedes link.
    restore(&mut c, revived_id).unwrap();
    assert_eq!(source_status(&c, old_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, new_src).unwrap(), "indexed");
    assert_eq!(supersedes_of(&c, new_src), None);
}

#[test]
fn near_duplicate_matches_nfd_and_nfc_both_orderings() {
    use super::*;
    let check = |incoming: &str, existing: &str| {
        let tokens = norm_tokens(incoming);
        let mut probe = DedupProbe::new(incoming, &tokens);
        let mut cand = DedupCandidate {
            source_id: 1,
            chunk_id: 1,
            text: existing.to_owned(),
            tokens: None,
            anchors: None,
        };
        is_near_duplicate(&mut probe, &mut cand)
    };
    assert!(check("resume build", "re\u{301}sume build"));
    assert!(check("re\u{301}sume build", "resume build"));
}

#[test]
fn session_is_trimmed_on_save_and_whitespace_only_rejected() {
    use super::*;
    let dir = tempfile::tempdir().unwrap();
    let mut c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    let saved = remember(
        &mut c,
        &json!([
            {
                "kind": "fact",
                "scope": "alpha",
                "text": "First fact from padded session.",
                "observed_at": "2026-12-01",
                "session": " s1 "
            },
            {
                "kind": "fact",
                "scope": "alpha",
                "text": "Second fact from canonical session.",
                "observed_at": "2026-12-01",
                "session": "s1"
            }
        ]),
        &[],
        "cli",
    )
    .unwrap();
    let id1 = saved["stored"][0]["id"].as_i64().unwrap();
    let id2 = saved["stored"][1]["id"].as_i64().unwrap();

    let sess = |id: i64| -> Option<String> {
        c.query_row(
            "SELECT m.session FROM memories m JOIN chunks ch ON ch.source_id=m.source_id WHERE ch.id=?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(sess(id1).as_deref(), Some("s1"));
    assert_eq!(sess(id2).as_deref(), Some("s1"));

    let blank_err = remember(
        &mut c,
        &json!([{
            "kind": "fact",
            "scope": "alpha",
            "text": "Third fact with blank session.",
            "observed_at": "2026-12-01",
            "session": "   "
        }]),
        &[],
        "cli",
    )
    .unwrap_err();
    assert!(
        format!("{blank_err:#}").contains("session"),
        "unexpected error for blank session: {blank_err:#}"
    );

    let only: HashSet<i64> = [id1, id2].into_iter().collect();
    let meta = crate::metadata_for_ids(&c, &[id1, id2]).unwrap();
    let assoc = crate::recall::associative_neighbors(
        &c,
        "alpha",
        &only,
        2,
        &[crate::recall::SeedInfo {
            id: id1,
            score: 1.0,
        }],
        &HashMap::new(),
        &meta,
    )
    .unwrap();
    assert!(
        assoc.get(&id2).copied().unwrap_or(0.0) > 0.0,
        "expected padded session ' s1 ' to link with 's1', got {assoc:?}"
    );
}
