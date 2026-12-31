//! Write- and read-side masking of anchors, tags and legacy rows (#1277). Every secret here is made up.

use crate::{
    PackMode, active_public_memories, anchored, anchored_in_scope, anchored_in_scope_with_anchor,
    anchored_under, context_pack, list, match_error_signatures, recall, remember, retag,
};
use rusqlite::Connection;
use serde_json::{Value, json};

const DAY: &str = "2026-12-01";

fn fake_key() -> String {
    format!("sk-{}", "a1b2c3d4".repeat(3))
}

fn db() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    (dir, c)
}

fn save(c: &mut Connection, scope: &str, text: &str, tags: &[&str], code: &[&str]) -> Value {
    remember(
        c,
        &json!([{"kind": "fact", "scope": scope, "text": text, "observed_at": DAY,
                 "tags": tags, "code": code}]),
        &[],
        "cli",
    )
    .unwrap()
}

fn stored(c: &Connection, table_column: &str) -> Vec<String> {
    let (table, column) = table_column.split_once('.').unwrap();
    c.prepare(&format!("SELECT {column} FROM {table} ORDER BY 1"))
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

#[test]
fn credentials_in_anchors_and_tags_are_not_stored() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let report = save(&mut c, "proj", "a fact", &["rust", &key], &[&key]);
    assert_eq!(report["secrets_redacted"], 2);
    assert_eq!(stored(&c, "memory_tags.tag"), ["rust"]);
    let anchors = stored(&c, "memory_anchors.anchor");
    assert_eq!(anchors.len(), 1);
    assert!(!anchors[0].contains(&key), "{anchors:?}");
}

#[test]
fn clean_anchors_and_tags_are_stored_as_given() {
    let (_dir, mut c) = db();
    let tags = ["project-context", "sk-learn", "token-budget"];
    let code = ["src/auth/token.rs", "redact_secrets", "secret::Store"];
    let report = save(&mut c, "proj", "a fact", &tags, &code);
    assert!(report.get("secrets_redacted").is_none(), "{report}");
    assert_eq!(stored(&c, "memory_tags.tag"), tags);
    let mut want = code;
    want.sort_unstable();
    assert_eq!(stored(&c, "memory_anchors.anchor"), want);
}

#[test]
fn personal_memories_are_stored_and_listed_as_written() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let text = format!("my key is {key}");
    let report = save(&mut c, "personal", &text, &[&key], &[&key]);
    assert!(report.get("secrets_redacted").is_none(), "{report}");
    assert_eq!(stored(&c, "memory_tags.tag"), [key.as_str()]);
    assert_eq!(stored(&c, "memory_anchors.anchor"), [key.as_str()]);
    let listed = list(&c, Some("personal"), None, 10, 0).unwrap();
    assert_eq!(listed["memories"][0]["text"], text);
    assert_eq!(listed["memories"][0]["tags"], json!([key]));
}

#[test]
fn retag_refuses_a_credential_tag_except_on_a_personal_memory() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let public = save(&mut c, "proj", "public", &[], &[]);
    let id = public["stored"][0]["id"].as_i64().unwrap();
    let err = retag(&mut c, id, std::slice::from_ref(&key), &[], false).unwrap_err();
    assert!(err.to_string().contains("credential"), "{err}");
    assert!(!err.to_string().contains(&key), "{err}");
    let private = save(&mut c, "personal", "private", &[], &[]);
    let id = private["stored"][0]["id"].as_i64().unwrap();
    retag(&mut c, id, std::slice::from_ref(&key), &[], false).unwrap();
}

/// A public row as an older binary could leave it: the credential is in the text and in a tag.
#[test]
fn legacy_rows_are_masked_by_list_pack_and_anchor_lookups() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let report = save(&mut c, "global", "placeholder", &["binding"], &["src/a.rs"]);
    let id = report["stored"][0]["id"].as_i64().unwrap();
    c.execute("UPDATE memories SET kind='preference'", [])
        .unwrap();
    c.execute(
        "UPDATE chunks SET text=?1 WHERE id=?2",
        rusqlite::params![format!("deploy with {key} today"), id],
    )
    .unwrap();
    c.execute(
        "INSERT INTO memory_tags SELECT source_id,?1 FROM chunks WHERE id=?2",
        rusqlite::params![key, id],
    )
    .unwrap();

    let (pack, _) = context_pack(&c, Some("proj"), 2000, 10, DAY, DAY, PackMode::Full).unwrap();
    let listed = list(&c, None, None, 10, 0).unwrap();
    let by_id = active_public_memories(&c, &[id]).unwrap();
    let anchored = anchored_in_scope(&c, &["src/a.rs".into()], Some("proj"), 5).unwrap();
    for rows in [
        &pack["memories"],
        &listed["memories"],
        &json!(by_id),
        &json!(anchored),
    ] {
        let row = &rows[0];
        let text = row["text"].as_str().unwrap();
        assert!(
            text.starts_with("deploy with ") && text.ends_with(" today"),
            "{text}"
        );
        assert!(!rows.to_string().contains(&key), "{rows}");
        assert_eq!(row["tags"], json!(["binding"]), "{rows}");
    }
    let shown = pack["memories"][0]["text"].as_str().unwrap();
    assert_eq!(pack["chars"], shown.chars().count());
}

/// Make the stored row what an older binary could have left: `text` in place of the saved one.
fn rewrite_text(c: &Connection, id: i64, text: &str) {
    c.execute(
        "UPDATE chunks SET text=?1 WHERE id=?2",
        rusqlite::params![text, id],
    )
    .unwrap();
}

fn add_tag(c: &Connection, id: i64, tag: &str) {
    c.execute(
        "INSERT INTO memory_tags SELECT source_id,?1 FROM chunks WHERE id=?2",
        rusqlite::params![tag, id],
    )
    .unwrap();
}

/// Every anchor lookup, over the memory anchored to `src/a.rs` and the signature `err:code:e0382`.
fn lookups(c: &Connection) -> Vec<(&'static str, Vec<Value>)> {
    let file = ["src/a.rs".to_string()];
    let signature = ["err:code:e0382".to_string()];
    vec![
        ("anchored", anchored(c, &file, 5).unwrap()),
        (
            "anchored_in_scope_with_anchor",
            anchored_in_scope_with_anchor(c, &file, Some("proj"), 5).unwrap(),
        ),
        (
            "anchored_under",
            anchored_under(c, "src", Some("proj"), 5).unwrap().1,
        ),
        (
            "match_error_signatures",
            match_error_signatures(c, &signature, &[], Some("proj"), 5).unwrap(),
        ),
    ]
}

fn fix(c: &mut Connection, text: &str, code: &[&str]) -> i64 {
    let report = remember(
        c,
        &json!([{"kind": "fix", "scope": "proj", "text": text, "observed_at": DAY, "code": code}]),
        &[],
        "cli",
    )
    .unwrap();
    report["stored"][0]["id"].as_i64().unwrap()
}

#[test]
fn legacy_rows_are_masked_by_recall_and_the_other_anchor_lookups() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let id = fix(
        &mut c,
        "zephyr deploy placeholder",
        &["src/a.rs", "err:code:e0382"],
    );
    rewrite_text(&c, id, &format!("zephyr deploy with {key} today"));
    add_tag(&c, id, "binding");
    add_tag(&c, id, &key);

    let mut all = lookups(&c);
    let recalled = recall(&c, "zephyr deploy", Some("proj"), 5, &[], &[]).unwrap();
    all.push(("recall", recalled["memories"].as_array().unwrap().clone()));
    for (name, rows) in all {
        assert_eq!(rows.len(), 1, "{name}: {rows:?}");
        let text = rows[0]["text"].as_str().unwrap();
        assert!(
            text.starts_with("zephyr deploy with ") && text.ends_with(" today"),
            "{name}: {text}"
        );
        assert!(!json!(rows).to_string().contains(&key), "{name}: {rows:?}");
        if let Some(tags) = rows[0].get("tags") {
            assert_eq!(*tags, json!(["binding"]), "{name}");
        }
    }
}

/// The signature is only in the text, so the lookup goes through the full-text fallback.
#[test]
fn a_legacy_row_found_by_the_signature_fallback_is_masked() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let id = fix(&mut c, "error[E0382]: use of moved value", &[]);
    rewrite_text(&c, id, &format!("error[E0382]: use of moved value, {key}"));
    c.execute("DELETE FROM memory_anchors", []).unwrap();
    let rows =
        match_error_signatures(&c, &["err:code:e0382".into()], &[], Some("proj"), 5).unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert!(!json!(rows).to_string().contains(&key), "{rows:?}");
}

#[test]
fn clean_rows_are_recalled_and_looked_up_as_written() {
    let (_dir, mut c) = db();
    let text = "zephyr deploy reads the token budget from src/a.rs";
    fix(&mut c, text, &["src/a.rs", "err:code:e0382"]);
    let mut all = lookups(&c);
    let recalled = recall(&c, "zephyr deploy", Some("proj"), 5, &[], &[]).unwrap();
    all.push(("recall", recalled["memories"].as_array().unwrap().clone()));
    for (name, rows) in all {
        assert_eq!(rows[0]["text"], text, "{name}");
    }
}

/// Recall and the anchor lookups read public rows only; the shared helper also leaves a `personal` row as written.
#[test]
fn a_personal_row_is_never_looked_up_and_never_masked() {
    let (_dir, mut c) = db();
    let key = fake_key();
    let text = format!("zephyr deploy key is {key}");
    save(&mut c, "personal", &text, &[&key], &["src/a.rs"]);
    let recalled = recall(&c, "zephyr deploy", Some("personal"), 5, &[], &[]).unwrap();
    assert_eq!(recalled["memories"], json!([]));
    for (name, rows) in lookups(&c) {
        assert!(rows.is_empty(), "{name}: {rows:?}");
    }
    let row = json!({"scope": "personal", "text": text, "tags": [key]});
    let mut shown = row.clone();
    crate::mask_row(&mut shown);
    assert_eq!(shown, row);
}
