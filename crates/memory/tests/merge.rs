//! Merging near-duplicate memories (#694): storage rules, the union of tags and anchors, and `restore` as the undo.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use footnote_memory::{
    GuardrailState, MAX_MERGE_GROUP, MAX_TAGS, guardrail_state_for_session, merge, plan_merge,
    recall, remember, restore,
};
use footnote_search::store;
use rusqlite::Connection;
use serde_json::{Value, json};

fn db() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let c = store::open(&dir.path().join("memory.db"), true).unwrap();
    (dir, c)
}

/// Saves memories and returns their ids (chunk ids), in order.
fn save(c: &mut Connection, items: Value) -> Vec<i64> {
    let report = remember(c, &items, &[], "cli").unwrap();
    report["stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect()
}

fn item(text: &str, scope: &str, tags: &[&str], code: &[&str]) -> Value {
    json!({"text": text, "kind": "fact", "scope": scope, "observed_at": "2026-11-20", "tags": tags, "code": code})
}

fn live(c: &Connection) -> Vec<(i64, String)> {
    let mut s = c
        .prepare(
            "SELECT ch.id, ch.text FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE s.status='indexed' ORDER BY ch.id",
        )
        .unwrap();
    s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn tags_and_anchors(c: &Connection, chunk: i64) -> (Vec<String>, Vec<String>) {
    let col = |sql: &str| -> Vec<String> {
        let mut s = c.prepare(sql).unwrap();
        s.query_map([chunk], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    (
        col(
            "SELECT tag FROM memory_tags t JOIN chunks c ON c.source_id=t.source_id WHERE c.id=?1 ORDER BY 1",
        ),
        col(
            "SELECT anchor FROM memory_anchors t JOIN chunks c ON c.source_id=t.source_id WHERE c.id=?1 ORDER BY 1",
        ),
    )
}

#[test]
fn a_merge_keeps_the_union_of_tags_and_anchors_and_supersedes_the_sources() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item(
                "Pool size is 64.",
                "alpha",
                &["rust", "db"],
                &["src/pool.rs"]
            ),
            item(
                "The connection pool holds 64 connections.",
                "alpha",
                &["db", "perf"],
                &["src/pool.rs", "Pool::new"]
            ),
            item("Deploys go out on Fridays.", "alpha", &["ops"], &[]),
        ]),
    );
    let plan = plan_merge(&c, &ids[..2]).unwrap();
    assert_eq!(plan.tags, ["db", "perf", "rust"]);
    assert_eq!(plan.anchors, ["Pool::new", "src/pool.rs"]);
    assert_eq!((plan.scope.as_str(), plan.kind.as_str()), ("alpha", "fact"));

    let merged = merge(
        &mut c,
        &ids[..2],
        "The connection pool holds 64 connections (Pool size is 64).",
    )
    .unwrap();
    let new = merged["merged"].as_i64().unwrap();
    assert_eq!(tags_and_anchors(&c, new), (plan.tags, plan.anchors));
    let ids_now: Vec<i64> = live(&c).iter().map(|m| m.0).collect();
    assert_eq!(ids_now, [ids[2], new]);
    let status: String = c
        .query_row(
            "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
            [ids[0]],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "superseded");
    // Recall finds the merged memory and no longer the retired ones.
    let found = recall(&c, "connection pool size", Some("alpha"), 4, &[], &[]).unwrap();
    let found: Vec<i64> = found["memories"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_i64().unwrap())
        .collect();
    assert_eq!(found, [new]);
}

#[test]
fn a_merge_may_keep_one_sources_own_wording() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Pool size is 64.", "alpha", &["rust"], &["src/pool.rs"]),
            item("The pool holds 64 connections.", "alpha", &["perf"], &[]),
        ]),
    );
    let merged = merge(&mut c, &ids, "Pool size is 64.").unwrap();
    assert_eq!(merged["merged"].as_i64().unwrap(), ids[0]);
    let now: Vec<i64> = live(&c).iter().map(|m| m.0).collect();
    assert_eq!(now, [ids[0]]);
    assert_eq!(
        tags_and_anchors(&c, ids[0]),
        (
            vec!["perf".to_string(), "rust".to_string()],
            vec!["src/pool.rs".to_string()]
        )
    );
}

#[test]
fn restore_undoes_the_whole_merge_and_leaves_the_live_set_as_it_was() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Pool size is 64.", "alpha", &["db"], &["a.rs"]),
            item("The pool holds 64 connections.", "alpha", &[], &[]),
            item("Other fact entirely.", "alpha", &[], &[]),
        ]),
    );
    let before = live(&c);
    let merged = merge(&mut c, &ids[..2], "Pool size is 64 connections.").unwrap();
    let new = merged["merged"].as_i64().unwrap();
    assert_ne!(live(&c), before);

    let report = restore(&mut c, ids[1]).unwrap();
    assert_eq!(report["undid_merge"], json!([new]));
    assert_eq!(report["also_restored"], json!([ids[0]]));
    assert_eq!(live(&c), before, "the live set is what it was");
    // The merged memory is history now; restoring it brings it back next to its sources, as a forget would.
    assert!(restore(&mut c, ids[0]).is_err(), "already live");
    let status: String = c
        .query_row(
            "SELECT s.status FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
            [new],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(status, "deleted");
    // Recall is back to what it found before the merge.
    let found = recall(&c, "pool connections", Some("alpha"), 4, &[], &[]).unwrap();
    assert_eq!(found["memories"].as_array().unwrap().len(), 2);

    // The same merge can be made again after an undo.
    merge(&mut c, &ids[..2], "Pool size is 64 connections.").unwrap();
    assert_eq!(live(&c).len(), 2);
}

#[test]
fn a_later_merge_of_a_merged_memory_is_undone_through_the_chain() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Pool size is 64.", "alpha", &[], &[]),
            item("The pool holds 64 connections.", "alpha", &[], &[]),
            item("Pool limit: 64 connections.", "alpha", &[], &[]),
        ]),
    );
    let before = live(&c);
    let m1 = merge(&mut c, &ids[..2], "Pool of 64 connections.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let m2 = merge(&mut c, &[m1, ids[2]], "The pool is 64 connections.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    assert_eq!(live(&c).iter().map(|m| m.0).collect::<Vec<_>>(), [m2]);
    restore(&mut c, ids[0]).unwrap();
    assert_eq!(live(&c), before);
}

#[test]
fn merges_across_scopes_kinds_globals_personals_and_non_memories_are_refused() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Alpha fact one.", "alpha", &[], &[]),
            item("Alpha fact two.", "alpha", &[], &[]),
            item("Beta fact.", "beta", &[], &[]),
            item("Global fact one.", "global", &[], &[]),
            item("Global fact two.", "user", &[], &[]),
            json!({"text": "Alpha session.", "kind": "session", "scope": "alpha", "observed_at": "2026-11-20"}),
        ]),
    );
    let personal = remember(
        &mut c,
        &json!([item("Personal fact.", "personal", &[], &[])]),
        &[],
        "cli",
    )
    .unwrap();
    assert_eq!(personal["stored"].as_array().unwrap().len(), 1);
    let personal_id: i64 = c
        .query_row(
            "SELECT ch.id FROM chunks ch JOIN memories m ON m.source_id=ch.source_id WHERE m.scope='personal'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let refuse = |c: &mut Connection, ids: &[i64], why: &str| {
        let err = merge(c, ids, "merged").unwrap_err().to_string();
        assert!(err.contains(why), "{err}");
        assert!(plan_merge(c, ids).is_err());
    };
    refuse(&mut c, &[ids[0], ids[2]], "different scopes");
    refuse(&mut c, &[ids[0], ids[5]], "different kinds");
    refuse(&mut c, &[ids[3], ids[4]], "global");
    refuse(&mut c, &[ids[0], ids[3]], "global");
    refuse(&mut c, &[ids[0], personal_id], "not a live memory");
    refuse(&mut c, &[personal_id, personal_id], "twice");
    refuse(&mut c, &[ids[0], ids[0]], "twice");
    refuse(&mut c, &[ids[0]], "2 to");
    refuse(&mut c, &[ids[0], 99_999], "not a live memory");
    refuse(&mut c, &[ids[0], ids[1], 99_999], "not a live memory");
    let too_many: Vec<i64> = (0..=MAX_MERGE_GROUP as i64).collect();
    refuse(&mut c, &too_many, "2 to");
    // Nothing changed.
    assert_eq!(live(&c).len(), 7);
}

#[test]
fn a_merge_that_would_lose_a_tag_or_text_is_refused_not_trimmed() {
    let (_d, mut c) = db();
    let many = |from: usize| -> Vec<String> {
        (from..from + MAX_TAGS - 2)
            .map(|i| format!("tag-{i}"))
            .collect()
    };
    let (a, b) = (many(0), many(100));
    let (a, b): (Vec<&str>, Vec<&str>) = (
        a.iter().map(String::as_str).collect(),
        b.iter().map(String::as_str).collect(),
    );
    let ids = save(
        &mut c,
        json!([
            item("One.", "alpha", &a, &[]),
            item("Two.", "alpha", &b, &[])
        ]),
    );
    let err = plan_merge(&c, &ids).unwrap_err().to_string();
    assert!(err.contains("tags together"), "{err}");

    let ids = save(
        &mut c,
        json!([
            item("Three.", "beta", &[], &[]),
            item("Four.", "beta", &[], &[]),
            item("Five.", "beta", &[], &[])
        ]),
    );
    let outsider = ids[2];
    let ids = &ids[..2];
    assert!(merge(&mut c, ids, "   ").is_err());
    assert!(merge(&mut c, ids, &"x".repeat(2001)).is_err());
    // The text of a live memory that is not a source has nothing to merge into.
    let err = merge(&mut c, ids, "Five.").unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(live(&c).len(), 5);
    assert!(live(&c).iter().any(|m| m.0 == outsider));
}

#[test]
fn restore_through_chained_merges_omits_retired_intermediate_from_also_restored() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Alpha fact.", "alpha", &[], &[]),
            item("Beta fact.", "alpha", &[], &[]),
            item("Gamma fact.", "alpha", &[], &[]),
        ]),
    );
    let (a, b, g) = (ids[0], ids[1], ids[2]);
    let m1 = merge(&mut c, &[a, b], "Merged AB.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let m2 = merge(&mut c, &[m1, g], "Merged ABG.").unwrap()["merged"]
        .as_i64()
        .unwrap();

    let res = restore(&mut c, a).unwrap();
    let undone: Vec<i64> = res["undid_merge"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    let also: Vec<i64> = res["also_restored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();

    assert!(
        undone.contains(&m1),
        "expected M1 ({m1}) in undid_merge: {undone:?}"
    );
    assert!(
        undone.contains(&m2),
        "expected M2 ({m2}) in undid_merge: {undone:?}"
    );
    assert!(
        also.contains(&b),
        "expected B ({b}) in also_restored: {also:?}"
    );
    assert!(
        also.contains(&g),
        "expected C ({g}) in also_restored: {also:?}"
    );
    assert!(
        !also.contains(&m1),
        "retired intermediate M1 ({m1}) must NOT be in also_restored: {also:?}"
    );
}

#[test]
fn merge_revives_recalled_row_and_clears_stale_recurrences_and_updates_saved_at() {
    let (_d, mut c) = db();
    let target_text = "Revived merged target.";
    let old_id = save(&mut c, json!([item(target_text, "alpha", &[], &[])]))[0];
    let old_source_id: i64 = c
        .query_row("SELECT source_id FROM chunks WHERE id=?1", [old_id], |r| {
            r.get(0)
        })
        .unwrap();
    c.execute(
        "UPDATE sources SET status='recalled' WHERE id=?1",
        [old_source_id],
    )
    .unwrap();
    c.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_recurrences(source_id INTEGER NOT NULL,session_id TEXT NOT NULL,seen_at INTEGER NOT NULL,PRIMARY KEY(source_id,session_id)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS memory_guarded_at(source_id INTEGER PRIMARY KEY,sessions_at_guard INTEGER NOT NULL,guarded_at INTEGER NOT NULL);",
    )
    .unwrap();
    c.execute(
        "INSERT INTO memory_recurrences VALUES(?1,'old-sess',100)",
        [old_source_id],
    )
    .unwrap();
    c.execute(
        "INSERT INTO memory_guarded_at VALUES(?1,3,100)",
        [old_source_id],
    )
    .unwrap();
    c.execute(
        "INSERT OR REPLACE INTO memory_saved_at VALUES(?1,100)",
        [old_source_id],
    )
    .unwrap();

    let pair = save(
        &mut c,
        json!([
            item("First live.", "alpha", &[], &[]),
            item("Second live.", "alpha", &[], &[]),
        ]),
    );
    let merged = merge(&mut c, &pair, target_text).unwrap();
    let merged_chunk = merged["merged"].as_i64().unwrap();
    let (status, merged_source_id): (String, i64) = c
        .query_row(
            "SELECT s.status, s.id FROM sources s JOIN chunks ch ON ch.source_id=s.id WHERE ch.id=?1",
            [merged_chunk],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(status, "indexed");
    assert_eq!(merged_source_id, old_source_id);

    let rec_count: i64 = c
        .query_row(
            "SELECT count(*) FROM memory_recurrences WHERE source_id=?1",
            [old_source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(rec_count, 0, "stale memory_recurrences should be cleared");

    let guard_count: i64 = c
        .query_row(
            "SELECT count(*) FROM memory_guarded_at WHERE source_id=?1",
            [old_source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(guard_count, 0, "stale memory_guarded_at should be cleared");

    let saved_at: i64 = c
        .query_row(
            "SELECT saved_at FROM memory_saved_at WHERE source_id=?1",
            [old_source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        saved_at > 100,
        "memory_saved_at should be updated, got {saved_at}"
    );
}

#[test]
fn merge_with_guarded_tag_syncs_guarded_marker() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            {"text": "Fix one.", "kind": "fix", "scope": "alpha", "observed_at": "2026-11-20", "tags": ["guarded"], "code": []},
            {"text": "Fix two.", "kind": "fix", "scope": "alpha", "observed_at": "2026-11-20", "tags": [], "code": []},
        ]),
    );
    let merged_id = merge(&mut c, &ids, "Merged fix.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let source_id: i64 = c
        .query_row(
            "SELECT source_id FROM chunks WHERE id=?1",
            [merged_id],
            |r| r.get(0),
        )
        .unwrap();
    let sessions_at_guard: i64 = c
        .query_row(
            "SELECT sessions_at_guard FROM memory_guarded_at WHERE source_id=?1",
            [source_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sessions_at_guard, 0);
    assert_eq!(
        guardrail_state_for_session(&c, merged_id, "").unwrap(),
        GuardrailState::None
    );
    assert_eq!(
        guardrail_state_for_session(&c, merged_id, "s1").unwrap(),
        GuardrailState::Broken { sessions: 1 }
    );
}

#[test]
fn merge_reusing_existing_merged_id_preserves_prior_lineage_for_restore() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("Alpha pool detail.", "alpha", &["db"], &[]),
            item("Beta pool detail.", "alpha", &["perf"], &[]),
            item("Gamma pool detail.", "alpha", &["ops"], &[]),
        ]),
    );
    let before = live(&c);
    let (a, b, g) = (ids[0], ids[1], ids[2]);

    // First merge creates M1 superseding A and B.
    let m1 = merge(&mut c, &[a, b], "Merged AB.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    // Second merge folds C into M1 while reusing M1's exact text (and id).
    let m2 = merge(&mut c, &[m1, g], "Merged AB.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    assert_eq!(m2, m1);

    // Restoring A must undo M1 and bring back both B and C (no stranded ancestors).
    let report = restore(&mut c, a).unwrap();
    assert_eq!(report["undid_merge"], json!([m1]));
    let also: Vec<i64> = report["also_restored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    assert!(also.contains(&b), "B ({b}) must be restored: {also:?}");
    assert!(also.contains(&g), "C ({g}) must be restored: {also:?}");
    assert_eq!(live(&c), before);
}

#[test]
fn merge_reusing_existing_merged_id_restores_ancestors_from_new_source_and_clears_undone_links() {
    let (_d, mut c) = db();
    let ids = save(
        &mut c,
        json!([
            item("First fact.", "alpha", &[], &[]),
            item("Second fact.", "alpha", &[], &[]),
            item("Third fact.", "alpha", &[], &[]),
            item("Fourth fact.", "alpha", &[], &[]),
            item("Fifth fact.", "alpha", &[], &[]),
        ]),
    );
    let (a, b, g, d, e) = (ids[0], ids[1], ids[2], ids[3], ids[4]);

    let m1 = merge(&mut c, &[a, b], "Shared merged wording.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let m2 = merge(&mut c, &[m1, g], "Shared merged wording.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    assert_eq!(m2, m1);

    // Restoring the newly folded source C must also restore prior ancestors A and B.
    restore(&mut c, g).unwrap();
    let live_ids: Vec<i64> = live(&c).iter().map(|m| m.0).collect();
    assert_eq!(live_ids, [a, b, g, d, e]);

    // After undo, reusing the same text for a fresh merge [D, E] revives the same source_id and drops stale live links to A, B, C.
    let m1_source: i64 = c
        .query_row("SELECT source_id FROM chunks WHERE id=?1", [m1], |r| {
            r.get(0)
        })
        .unwrap();
    let m3 = merge(&mut c, &[d, e], "Shared merged wording.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let m3_source: i64 = c
        .query_row("SELECT source_id FROM chunks WHERE id=?1", [m3], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(m3_source, m1_source);
    let report = restore(&mut c, d).unwrap();
    assert_eq!(report["undid_merge"], json!([m3]));
    assert_eq!(report["also_restored"], json!([e]));
    let live_ids: Vec<i64> = live(&c).iter().map(|m| m.0).collect();
    assert_eq!(live_ids, [a, b, g, d, e]);
}
