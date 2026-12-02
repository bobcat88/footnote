//! Merging near-duplicate memories (#694): storage rules, the union of tags and anchors, and `restore` as the undo.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use footnote_memory::{MAX_MERGE_GROUP, MAX_TAGS, merge, plan_merge, recall, remember, restore};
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
            item("Four.", "beta", &[], &[])
        ]),
    );
    assert!(merge(&mut c, &ids, "   ").is_err());
    assert!(merge(&mut c, &ids, &"x".repeat(2001)).is_err());
    let err = merge(&mut c, &ids, "Three.").unwrap_err().to_string();
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(live(&c).len(), 4);
}
