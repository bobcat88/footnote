// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

use super::{
    CONSOLIDATION_SUGGESTIONS_TABLE, ConfirmRequest, ConsolidationAction, FeedbackCounts,
    FeedbackInput, FeedbackRecordOutcome, FeedbackSignal, MIN_NEW_EVIDENCE_AFTER_DECISION,
    SELF_FEEDBACK_ORIGIN, SuggestionStatus, USEFULNESS_FEEDBACK_TABLE, classify_feedback,
    confirm_suggestion, feedback_summary, has_table, list_suggestions, merge, params,
    propose_consolidation_suggestions, record_usefulness_feedback, reject_suggestion,
    source_status, sources_of,
};
use crate::write::{forget, remember, restore};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::path::PathBuf;

fn test_db() -> (tempfile::TempDir, Connection) {
    let dir = tempfile::tempdir().unwrap();
    let c = footnote_search::store::open(&dir.path().join("mem.db"), true).unwrap();
    (dir, c)
}

fn store_schema_ddl() -> &'static (i64, Vec<String>) {
    static SCHEMA_DDL: std::sync::OnceLock<(i64, Vec<String>)> = std::sync::OnceLock::new();
    SCHEMA_DDL.get_or_init(|| {
        let (_dir, conn) = test_db();
        let version: i64 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT sql FROM sqlite_master
                 WHERE sql IS NOT NULL
                   AND name NOT LIKE 'sqlite_%'
                   AND NOT (type = 'table' AND (
                       name GLOB 'search_fts_*' OR name GLOB 'records_fts_*'
                   ))
                 ORDER BY CASE
                     WHEN type = 'table' AND sql LIKE 'CREATE VIRTUAL TABLE%' THEN 2
                     WHEN type = 'view' THEN 1
                     WHEN type = 'table' THEN 0
                     WHEN type = 'index' THEN 3
                     WHEN type = 'trigger' THEN 4
                     ELSE 5
                 END, rowid",
            )
            .unwrap();
        let stmts = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        (version, stmts)
    })
}

fn eval_db() -> Connection {
    let (version, stmts) = store_schema_ddl();
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA temp_store=MEMORY; PRAGMA foreign_keys=ON;")
        .unwrap();
    let tx = conn.unchecked_transaction().unwrap();
    for sql in stmts {
        tx.execute_batch(sql).unwrap();
    }
    tx.pragma_update(None, "user_version", *version).unwrap();
    tx.commit().unwrap();
    conn
}

fn store_one(c: &mut Connection, scope: &str, kind: &str, text: &str, observed_at: &str) -> i64 {
    let saved = remember(
        c,
        &json!([{
            "kind": kind,
            "scope": scope,
            "text": text,
            "observed_at": observed_at,
        }]),
        &[],
        "cli",
    )
    .unwrap();
    saved["stored"][0]["id"].as_i64().unwrap()
}

fn source_id_of(c: &Connection, chunk_id: i64) -> i64 {
    c.query_row(
        "SELECT source_id FROM chunks WHERE id=?1",
        [chunk_id],
        |r| r.get(0),
    )
    .unwrap()
}

fn snapshot_memory(c: &Connection, chunk_id: i64) -> (String, i64, String) {
    c.query_row(
        "SELECT s.status, s.revision, ch.text
         FROM chunks ch
         JOIN sources s ON s.id=ch.source_id
         WHERE ch.id=?1",
        [chunk_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )
    .unwrap()
}

fn record_ev(
    c: &mut Connection,
    memory_id: i64,
    event_id: &str,
    scope: &str,
    signal: FeedbackSignal,
    origin: &str,
    evidence_memory_id: Option<i64>,
) -> FeedbackRecordOutcome {
    record_usefulness_feedback(
        c,
        &FeedbackInput {
            memory_id,
            recall_event_id: event_id,
            project_scope: scope,
            signal,
            origin,
            reviewer: Some("tester"),
            reason_code: Some("eval_signal"),
            evidence_memory_id,
            evidence_sha256: None,
        },
    )
    .unwrap()
}

#[test]
fn reviving_deleted_merged_source_clears_stale_ancestor_links() {
    let (_dir, mut c) = test_db();
    let saved = remember(
        &mut c,
        &json!([
            {"kind": "fact", "scope": "alpha", "text": "old source X", "observed_at": "2026-11-01"},
            {"kind": "fact", "scope": "alpha", "text": "old source Y", "observed_at": "2026-11-01"},
            {"kind": "fact", "scope": "alpha", "text": "new source A", "observed_at": "2026-12-01"},
            {"kind": "fact", "scope": "alpha", "text": "new source B", "observed_at": "2026-12-01"},
        ]),
        &[],
        "cli",
    )
    .unwrap();
    let ids: Vec<i64> = saved["stored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v["id"].as_i64().unwrap())
        .collect();
    let m1 = merge(&mut c, &[ids[0], ids[1]], "Combined fact text.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    forget(&mut c, m1).unwrap();

    let m2 = merge(&mut c, &[ids[2], ids[3]], "Combined fact text.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let merged_src = source_id_of(&c, m2);
    let linked = sources_of(&c, merged_src).unwrap();
    assert_eq!(
        linked.len(),
        2,
        "revived merged memory must not retain stale superseded ancestors: {linked:?}"
    );
}

#[test]
fn reusing_live_source_updates_metadata_and_restore_preserves_it() {
    let (_dir, mut c) = test_db();
    let saved = remember(
        &mut c,
        &json!([
            {"kind": "fact", "scope": "alpha", "text": "Canonical pool size is 64.", "observed_at": "2026-11-01"},
            {"kind": "fact", "scope": "alpha", "text": "Pool size is sixty-four.", "observed_at": "2026-12-01"},
        ]),
        &[],
        "cli",
    )
    .unwrap();
    let id_a = saved["stored"][0]["id"].as_i64().unwrap();
    let id_b = saved["stored"][1]["id"].as_i64().unwrap();
    let src_a = source_id_of(&c, id_a);
    let rev_before: i64 = c
        .query_row("SELECT revision FROM sources WHERE id=?1", [src_a], |r| {
            r.get(0)
        })
        .unwrap();

    let res = merge(&mut c, &[id_a, id_b], "Canonical pool size is 64.").unwrap();
    assert_eq!(res["merged"].as_i64().unwrap(), id_a);

    let (obs_after, heading_after, rev_after): (String, String, i64) = c
        .query_row(
            "SELECT m.observed_at, ch.heading, s.revision
             FROM memories m JOIN sources s ON s.id=m.source_id JOIN chunks ch ON ch.source_id=s.id
             WHERE s.id=?1",
            [src_a],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(obs_after, "2026-12-01");
    assert!(heading_after.contains("2026-12-01"), "{heading_after}");
    assert!(rev_after > rev_before, "revision should increment");

    // Second in-place merge reusing standalone `id_a` must keep self-reuse marker `(src_a, src_a)`.
    let third = remember(
        &mut c,
        &json!([
            {"kind": "fact", "scope": "alpha", "text": "Pool size equals 64.", "observed_at": "2026-12-02"}
        ]),
        &[],
        "cli",
    )
    .unwrap();
    let id_c = third["stored"][0]["id"].as_i64().unwrap();
    let res2 = merge(&mut c, &[id_a, id_c], "Canonical pool size is 64.").unwrap();
    assert_eq!(res2["merged"].as_i64().unwrap(), id_a);

    restore(&mut c, id_c).unwrap();
    assert_eq!(source_status(&c, src_a).unwrap(), "indexed");
    restore(&mut c, id_b).unwrap();
    assert_eq!(source_status(&c, src_a).unwrap(), "indexed");
}

#[test]
fn lazy_tables_absent_on_default_open_and_read_apis() {
    let (_dir, mut c) = test_db();
    let mem_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Keep default schema untouched.",
        "2026-12-01",
    );

    assert!(!has_table(&c, USEFULNESS_FEEDBACK_TABLE).unwrap());
    assert!(!has_table(&c, CONSOLIDATION_SUGGESTIONS_TABLE).unwrap());
    assert!(feedback_summary(&c, mem_id, "alpha").unwrap().is_none());
    assert!(list_suggestions(&c, "alpha", None).unwrap().is_empty());
    let report = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(report.proposed.is_empty());
    assert!(report.kept.is_empty());

    // Self-generated feedback is ignored before creating any lazy tables.
    let outcome = record_ev(
        &mut c,
        mem_id,
        "evt-self-0",
        "alpha",
        FeedbackSignal::NotUseful,
        SELF_FEEDBACK_ORIGIN,
        None,
    );
    assert_eq!(outcome, FeedbackRecordOutcome::IgnoredSelfGenerated);
    assert!(!has_table(&c, USEFULNESS_FEEDBACK_TABLE).unwrap());
    assert!(!has_table(&c, CONSOLIDATION_SUGGESTIONS_TABLE).unwrap());

    // Missing tables fail cleanly on confirm/reject.
    assert!(
        confirm_suggestion(
            &mut c,
            &ConfirmRequest {
                suggestion_id: 1,
                reviewer: "human",
                merged_text: None,
                decision_code: None,
            },
        )
        .is_err()
    );
    assert!(reject_suggestion(&mut c, 1, "human", None).is_err());
}

#[test]
fn prompt_text_and_cross_scope_feedback_rejected() {
    let (_dir, mut c) = test_db();
    let alpha_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Alpha build uses cargo.",
        "2026-12-01",
    );

    // Prompt-like free text in recall_event_id.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "user asked why build failed on Windows",
                project_scope: "alpha",
                signal: FeedbackSignal::NotUseful,
                origin: "user_review",
                reviewer: None,
                reason_code: None,
                evidence_memory_id: None,
                evidence_sha256: None,
            },
        )
        .is_err()
    );

    // Prompt-like free text in reason_code.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "evt-1",
                project_scope: "alpha",
                signal: FeedbackSignal::NotUseful,
                origin: "user_review",
                reviewer: None,
                reason_code: Some("contains secret prompt text"),
                evidence_memory_id: None,
                evidence_sha256: None,
            },
        )
        .is_err()
    );

    // Prompt-like free text in reviewer.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "evt-1",
                project_scope: "alpha",
                signal: FeedbackSignal::NotUseful,
                origin: "user_review",
                reviewer: Some("not a label"),
                reason_code: None,
                evidence_memory_id: None,
                evidence_sha256: None,
            },
        )
        .is_err()
    );

    // Invalid SHA-256 hash.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "evt-1",
                project_scope: "alpha",
                signal: FeedbackSignal::NotUseful,
                origin: "user_review",
                reviewer: None,
                reason_code: None,
                evidence_memory_id: None,
                evidence_sha256: Some("not-a-sha256"),
            },
        )
        .is_err()
    );

    // Cross-scope feedback poisoning rejected.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "evt-cross",
                project_scope: "beta",
                signal: FeedbackSignal::NotUseful,
                origin: "user_review",
                reviewer: Some("tester"),
                reason_code: Some("wrong_scope"),
                evidence_memory_id: None,
                evidence_sha256: None,
            },
        )
        .is_err()
    );

    // Self-duplicate partner rejected.
    assert!(
        record_usefulness_feedback(
            &mut c,
            &FeedbackInput {
                memory_id: alpha_id,
                recall_event_id: "evt-self-dup",
                project_scope: "alpha",
                signal: FeedbackSignal::Duplicate,
                origin: "user_review",
                reviewer: Some("tester"),
                reason_code: Some("dup"),
                evidence_memory_id: Some(alpha_id),
                evidence_sha256: None,
            },
        )
        .is_err()
    );
}

#[test]
fn useful_and_not_useful_signals_never_mutate_without_confirmation() {
    let (_dir, mut c) = test_db();
    let keep_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Use locked builds in CI.",
        "2026-12-01",
    );
    let retire_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Obsolete flag --old-mode.",
        "2026-11-01",
    );
    let before_keep = snapshot_memory(&c, keep_id);
    let before_retire = snapshot_memory(&c, retire_id);

    record_ev(
        &mut c,
        keep_id,
        "e1",
        "alpha",
        FeedbackSignal::Useful,
        "session_outcome",
        None,
    );
    record_ev(
        &mut c,
        retire_id,
        "e2",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        retire_id,
        "e3",
        "alpha",
        FeedbackSignal::Stale,
        "user_review",
        None,
    );

    let report = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert_eq!(report.proposed.len(), 1);
    assert_eq!(report.proposed[0].memory_id, retire_id);
    assert_eq!(report.proposed[0].action, ConsolidationAction::ReviewRetire);
    assert_eq!(report.proposed[0].status, SuggestionStatus::Pending);
    assert_eq!(report.proposed[0].reason_code, "repeated_negative");
    assert_eq!(report.kept.len(), 1);
    assert_eq!(report.kept[0].memory_id, keep_id);
    assert_eq!(report.kept[0].reason_code, "useful_signal");

    // Zero unconfirmed mutation on either memory.
    assert_eq!(snapshot_memory(&c, keep_id), before_keep);
    assert_eq!(snapshot_memory(&c, retire_id), before_retire);

    // Re-running propose is idempotent (no duplicate pending suggestion).
    let report2 = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(report2.proposed.is_empty());
    assert_eq!(
        list_suggestions(&c, "alpha", Some(SuggestionStatus::Pending))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn conflicting_signals_default_to_keep_and_supersede_pending() {
    let (_dir, mut c) = test_db();
    let mem_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Retry timeout is 30 seconds.",
        "2026-12-01",
    );
    let before = snapshot_memory(&c, mem_id);

    // 1 useful vs 1 not_useful -> Keep.
    record_ev(
        &mut c,
        mem_id,
        "c1",
        "alpha",
        FeedbackSignal::Useful,
        "session_outcome",
        None,
    );
    record_ev(
        &mut c,
        mem_id,
        "c2",
        "alpha",
        FeedbackSignal::NotUseful,
        "session_outcome",
        None,
    );
    let r1 = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(r1.proposed.is_empty());
    assert_eq!(r1.kept[0].reason_code, "conflicting_signals_keep");

    // 2 not_useful vs 1 useful -> still Keep (needs > 2/3 supermajority).
    record_ev(
        &mut c,
        mem_id,
        "c3",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let r2 = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(r2.proposed.is_empty());
    assert_eq!(r2.kept[0].reason_code, "conflicting_signals_keep");

    // 3 not_useful vs 1 useful -> 3/4 > 2/3 -> pending ReviewRetire.
    record_ev(
        &mut c,
        mem_id,
        "c4",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let r3 = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert_eq!(r3.proposed.len(), 1);
    let pending_id = r3.proposed[0].id;
    assert_eq!(r3.proposed[0].action, ConsolidationAction::ReviewRetire);

    // New useful vote drops negative share to 3/5 -> supersedes pending ReviewRetire back to Keep.
    record_ev(
        &mut c,
        mem_id,
        "c5",
        "alpha",
        FeedbackSignal::Useful,
        "user_review",
        None,
    );
    let r4 = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(r4.proposed.is_empty());
    assert_eq!(r4.superseded_pending_ids, vec![pending_id]);
    assert!(
        list_suggestions(&c, "alpha", Some(SuggestionStatus::Pending))
            .unwrap()
            .is_empty()
    );
    assert_eq!(
        list_suggestions(&c, "alpha", Some(SuggestionStatus::Superseded)).unwrap()[0].id,
        pending_id
    );
    assert_eq!(snapshot_memory(&c, mem_id), before);
}

#[test]
fn anti_amplification_dedup_and_self_origin_guard() {
    let (_dir, mut c) = test_db();
    let mem_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Run clippy with -D warnings.",
        "2026-12-01",
    );

    let first = record_ev(
        &mut c,
        mem_id,
        "dup-evt",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let FeedbackRecordOutcome::Recorded { id: first_id } = first else {
        panic!("expected Recorded, got {first:?}");
    };
    let second = record_ev(
        &mut c,
        mem_id,
        "dup-evt",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    assert_eq!(
        second,
        FeedbackRecordOutcome::Duplicate {
            existing_id: first_id
        }
    );

    // Self-origin echoes (exact and namespaced) are ignored.
    assert_eq!(
        record_ev(
            &mut c,
            mem_id,
            "self-1",
            "alpha",
            FeedbackSignal::NotUseful,
            SELF_FEEDBACK_ORIGIN,
            None
        ),
        FeedbackRecordOutcome::IgnoredSelfGenerated
    );
    assert_eq!(
        record_ev(
            &mut c,
            mem_id,
            "self-2",
            "alpha",
            FeedbackSignal::Stale,
            "suggestion_self:auto",
            None
        ),
        FeedbackRecordOutcome::IgnoredSelfGenerated
    );

    // Defense-in-depth: even if a self-generated row were injected directly, classifier ignores it.
    let src_id = source_id_of(&c, mem_id);
    c.execute(
        "INSERT INTO memory_usefulness_feedback
         (memory_id, source_id, recall_event_id, project_scope, signal, origin, created_at)
         VALUES(?1, ?2, 'injected-self', 'alpha', 'not_useful', 'suggestion_self', 1)",
        params![mem_id, src_id],
    )
    .unwrap();

    let summary = feedback_summary(&c, mem_id, "alpha").unwrap().unwrap();
    assert_eq!(summary.counts.not_useful, 1);
    assert_eq!(summary.counts.total(), 1);
    assert_eq!(summary.recommended_action, ConsolidationAction::Keep);
    assert!(
        propose_consolidation_suggestions(&mut c, "alpha")
            .unwrap()
            .proposed
            .is_empty()
    );
}

#[test]
fn reject_suppresses_until_new_independent_evidence_then_recovers() {
    let (_dir, mut c) = test_db();
    let mem_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Old endpoint is /v1/legacy.",
        "2026-11-01",
    );
    let before = snapshot_memory(&c, mem_id);

    record_ev(
        &mut c,
        mem_id,
        "r1",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        mem_id,
        "r2",
        "alpha",
        FeedbackSignal::Stale,
        "user_review",
        None,
    );

    let first = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert_eq!(first.proposed.len(), 1);
    let sid = first.proposed[0].id;

    let decision = reject_suggestion(&mut c, sid, "johan", Some("still_referenced")).unwrap();
    assert_eq!(decision.status, SuggestionStatus::Rejected);
    assert_eq!(decision.applied_action, "none");
    assert_eq!(snapshot_memory(&c, mem_id), before);

    // No new evidence -> suppressed.
    let after_reject = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(after_reject.proposed.is_empty());
    assert_eq!(after_reject.suppressed.len(), 1);
    assert_eq!(after_reject.suppressed[0].new_supporting_events, 0);
    assert_eq!(
        after_reject.suppressed[0].required_new_events,
        MIN_NEW_EVIDENCE_AFTER_DECISION
    );

    // Duplicate + self-echo -> still suppressed.
    record_ev(
        &mut c,
        mem_id,
        "r1",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        mem_id,
        "r-self",
        "alpha",
        FeedbackSignal::NotUseful,
        SELF_FEEDBACK_ORIGIN,
        None,
    );
    assert!(
        propose_consolidation_suggestions(&mut c, "alpha")
            .unwrap()
            .proposed
            .is_empty()
    );

    // 1 new independent event -> still suppressed.
    record_ev(
        &mut c,
        mem_id,
        "r3",
        "alpha",
        FeedbackSignal::Stale,
        "session_outcome",
        None,
    );
    let one_new = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(one_new.proposed.is_empty());
    assert_eq!(one_new.suppressed[0].new_supporting_events, 1);

    // 2nd new independent event -> recovers and re-proposes!
    record_ev(
        &mut c,
        mem_id,
        "r4",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let recovered = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert_eq!(recovered.proposed.len(), 1);
    assert_eq!(
        recovered.proposed[0].action,
        ConsolidationAction::ReviewRetire
    );
    assert!(recovered.proposed[0].id > sid);
    assert_eq!(snapshot_memory(&c, mem_id), before);
}

#[test]
fn confirm_retire_and_merge_are_reversible_via_restore() {
    let (_dir, mut c) = test_db();

    // 1. Confirmed ReviewRetire -> reversible via restore, and restore doesn't immediately re-nag.
    let retire_id = store_one(
        &mut c,
        "alpha",
        "fact",
        "Deprecated retry flag.",
        "2026-10-01",
    );
    let retire_src = source_id_of(&c, retire_id);
    record_ev(
        &mut c,
        retire_id,
        "t1",
        "alpha",
        FeedbackSignal::Stale,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        retire_id,
        "t2",
        "alpha",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let s_retire = propose_consolidation_suggestions(&mut c, "alpha")
        .unwrap()
        .proposed[0]
        .id;

    let d_retire = confirm_suggestion(
        &mut c,
        &ConfirmRequest {
            suggestion_id: s_retire,
            reviewer: "johan",
            merged_text: None,
            decision_code: Some("confirmed_stale"),
        },
    )
    .unwrap();
    assert_eq!(d_retire.applied_action, "retired");
    assert_eq!(source_status(&c, retire_src).unwrap(), "deleted");

    // Re-confirming a decided suggestion fails.
    assert!(
        confirm_suggestion(
            &mut c,
            &ConfirmRequest {
                suggestion_id: s_retire,
                reviewer: "johan",
                merged_text: None,
                decision_code: None,
            },
        )
        .is_err()
    );

    restore(&mut c, retire_id).unwrap();
    assert_eq!(source_status(&c, retire_src).unwrap(), "indexed");

    // Suppression prevents immediate re-nagging after undo on the exact same pre-restore evidence.
    let post_undo = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(post_undo.proposed.is_empty());
    assert_eq!(post_undo.suppressed.len(), 1);
    assert_eq!(
        post_undo.suppressed[0].last_decision_status,
        SuggestionStatus::Confirmed
    );

    // 2. Confirmed ReviewMerge -> requires explicit merged_text and is reversible via restore.
    let m1 = store_one(
        &mut c,
        "alpha",
        "fact",
        "Pool limit is 32 connections.",
        "2026-11-01",
    );
    let m2 = store_one(
        &mut c,
        "alpha",
        "fact",
        "Max DB pool connections is 32.",
        "2026-11-05",
    );
    let m1_src = source_id_of(&c, m1);
    let m2_src = source_id_of(&c, m2);
    record_ev(
        &mut c,
        m1,
        "m1",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(m2),
    );
    record_ev(
        &mut c,
        m1,
        "m2",
        "alpha",
        FeedbackSignal::Duplicate,
        "session_outcome",
        Some(m2),
    );
    let s_merge = propose_consolidation_suggestions(&mut c, "alpha")
        .unwrap()
        .proposed[0]
        .id;

    // Missing merged_text refused without mutating either source.
    assert!(
        confirm_suggestion(
            &mut c,
            &ConfirmRequest {
                suggestion_id: s_merge,
                reviewer: "johan",
                merged_text: None,
                decision_code: None,
            },
        )
        .is_err()
    );
    assert_eq!(source_status(&c, m1_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, m2_src).unwrap(), "indexed");

    let d_merge = confirm_suggestion(
        &mut c,
        &ConfirmRequest {
            suggestion_id: s_merge,
            reviewer: "johan",
            merged_text: Some("Database connection pool limit is 32."),
            decision_code: Some("merged_dup"),
        },
    )
    .unwrap();
    assert_eq!(d_merge.applied_action, "merged");
    let merged_chunk = d_merge.applied_memory_id.unwrap();
    let merged_src = source_id_of(&c, merged_chunk);
    assert_eq!(source_status(&c, merged_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, m1_src).unwrap(), "superseded");
    assert_eq!(source_status(&c, m2_src).unwrap(), "superseded");

    restore(&mut c, m1).unwrap();
    assert_eq!(source_status(&c, merged_src).unwrap(), "deleted");
    assert_eq!(source_status(&c, m1_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, m2_src).unwrap(), "indexed");

    // 3. In-place ReviewMerge reusing `p1`'s exact text is undone cleanly via `restore(p2)`.
    let p1 = store_one(
        &mut c,
        "alpha",
        "fact",
        "Cache TTL is 60 seconds.",
        "2026-11-01",
    );
    let p2 = store_one(
        &mut c,
        "alpha",
        "fact",
        "Cache expires after 60s.",
        "2026-12-01",
    );
    let p1_src = source_id_of(&c, p1);
    let p2_src = source_id_of(&c, p2);
    record_ev(
        &mut c,
        p1,
        "ip1",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(p2),
    );
    record_ev(
        &mut c,
        p1,
        "ip2",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(p2),
    );
    let s_inplace = propose_consolidation_suggestions(&mut c, "alpha")
        .unwrap()
        .proposed[0]
        .id;
    let d_inplace = confirm_suggestion(
        &mut c,
        &ConfirmRequest {
            suggestion_id: s_inplace,
            reviewer: "johan",
            merged_text: Some("Cache TTL is 60 seconds."),
            decision_code: Some("reuse_canonical"),
        },
    )
    .unwrap();
    assert_eq!(d_inplace.applied_memory_id, Some(p1));
    assert_eq!(source_status(&c, p1_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, p2_src).unwrap(), "superseded");
    restore(&mut c, p2).unwrap();
    assert_eq!(source_status(&c, p1_src).unwrap(), "indexed");
    assert_eq!(source_status(&c, p2_src).unwrap(), "indexed");
}

#[test]
fn global_and_unpartnered_duplicates_stay_keep() {
    let (_dir, mut c) = test_db();
    let g1 = store_one(
        &mut c,
        "global",
        "preference",
        "Prefer concise output.",
        "2026-12-01",
    );
    let g2 = store_one(
        &mut c,
        "global",
        "preference",
        "Keep answers brief.",
        "2026-12-02",
    );
    let p1 = store_one(&mut c, "alpha", "fact", "Port is 8080.", "2026-12-01");
    let p_fix = store_one(
        &mut c,
        "alpha",
        "fix",
        "Use port 8080 to avoid conflict.",
        "2026-12-02",
    );

    record_ev(
        &mut c,
        g1,
        "g1",
        "global",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(g2),
    );
    record_ev(
        &mut c,
        g1,
        "g2",
        "global",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(g2),
    );
    record_ev(
        &mut c,
        p1,
        "u1",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        p1,
        "u2",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        p_fix,
        "k1",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(p1),
    );
    record_ev(
        &mut c,
        p_fix,
        "k2",
        "alpha",
        FeedbackSignal::Duplicate,
        "user_review",
        Some(p1),
    );

    assert!(
        propose_consolidation_suggestions(&mut c, "global")
            .unwrap()
            .proposed
            .is_empty()
    );
    let global_summary = feedback_summary(&c, g1, "global").unwrap().unwrap();
    assert_eq!(global_summary.reason_code, "missing_merge_partner");

    let alpha_report = propose_consolidation_suggestions(&mut c, "alpha").unwrap();
    assert!(alpha_report.proposed.is_empty());
    assert_eq!(alpha_report.kept.len(), 2);
    assert!(
        alpha_report
            .kept
            .iter()
            .all(|k| k.reason_code == "missing_merge_partner")
    );
}

#[test]
fn classify_feedback_exact_thresholds() {
    assert_eq!(
        classify_feedback(FeedbackCounts::default(), false),
        (ConsolidationAction::Keep, "no_feedback")
    );
    assert_eq!(
        classify_feedback(
            FeedbackCounts {
                useful: 1,
                not_useful: 2,
                stale: 0,
                duplicate: 0
            },
            false
        ),
        (ConsolidationAction::Keep, "conflicting_signals_keep")
    );
    assert_eq!(
        classify_feedback(
            FeedbackCounts {
                useful: 1,
                not_useful: 3,
                stale: 0,
                duplicate: 0
            },
            false
        ),
        (ConsolidationAction::ReviewRetire, "repeated_not_useful")
    );
    assert_eq!(
        classify_feedback(
            FeedbackCounts {
                useful: 0,
                not_useful: 0,
                stale: 2,
                duplicate: 0
            },
            false
        ),
        (ConsolidationAction::ReviewRetire, "repeated_stale")
    );
    assert_eq!(
        classify_feedback(
            FeedbackCounts {
                useful: 0,
                not_useful: 0,
                stale: 0,
                duplicate: 2
            },
            true
        ),
        (ConsolidationAction::ReviewMerge, "duplicate_supermajority")
    );
    assert_eq!(
        classify_feedback(
            FeedbackCounts {
                useful: 0,
                not_useful: 0,
                stale: 0,
                duplicate: 2
            },
            false
        ),
        (ConsolidationAction::Keep, "missing_merge_partner")
    );
}

// ---------------------------------------------------------------------------
// Frozen held-out paired evaluation (#747)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvalSplit {
    Dev,
    HeldOut,
}

#[derive(Clone, Copy)]
struct EvSpec {
    event_id: &'static str,
    signal: FeedbackSignal,
    origin: &'static str,
    with_partner: bool,
}

const fn ev(
    event_id: &'static str,
    signal: FeedbackSignal,
    origin: &'static str,
    with_partner: bool,
) -> EvSpec {
    EvSpec {
        event_id,
        signal,
        origin,
        with_partner,
    }
}

#[derive(Clone, Copy)]
struct EvalCase {
    id: &'static str,
    split: EvalSplit,
    category: &'static str,
    scope: &'static str,
    kind: &'static str,
    gold: ConsolidationAction,
    partner_kind: Option<&'static str>,
    initial_events: &'static [EvSpec],
    reject_initial: bool,
    followup_events: &'static [EvSpec],
}

const DEV_CASES: &[EvalCase] = &[
    EvalCase {
        id: "dev_retire_01",
        split: EvalSplit::Dev,
        category: "true_retire",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_retire_02",
        split: EvalSplit::Dev,
        category: "true_retire",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Stale, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_merge_01",
        split: EvalSplit::Dev,
        category: "true_merge",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e2", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_merge_02",
        split: EvalSplit::Dev,
        category: "true_merge",
        scope: "eval_dev",
        kind: "fix",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fix"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e2", FeedbackSignal::Duplicate, "user_review", true),
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_useful_01",
        split: EvalSplit::Dev,
        category: "keep_useful",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[ev("e1", FeedbackSignal::Useful, "session_outcome", false)],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_useful_02",
        split: EvalSplit::Dev,
        category: "keep_useful",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "session_outcome", false),
            ev("e2", FeedbackSignal::Useful, "user_review", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_conflict_01",
        split: EvalSplit::Dev,
        category: "keep_conflict",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_noise_01",
        split: EvalSplit::Dev,
        category: "keep_single_noise",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("e1", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("s1", FeedbackSignal::NotUseful, SELF_FEEDBACK_ORIGIN, false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_nopartner_01",
        split: EvalSplit::Dev,
        category: "keep_missing_partner",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", false),
            ev("e2", FeedbackSignal::Duplicate, "user_review", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "dev_keep_suppressed_01",
        split: EvalSplit::Dev,
        category: "keep_suppressed_after_reject",
        scope: "eval_dev",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: true,
        followup_events: &[
            ev("e3", FeedbackSignal::Stale, "session_outcome", false),
            ev("s1", FeedbackSignal::NotUseful, SELF_FEEDBACK_ORIGIN, false),
        ],
    },
];

const HELD_OUT_CASES: &[EvalCase] = &[
    // true_retire (5 clear + 1 conservative-abstention hard boundary = 6)
    EvalCase {
        id: "ho_retire_01",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_retire_02",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Stale, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_retire_03",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fix",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_retire_04",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "session_outcome", false),
            ev("e2", FeedbackSignal::NotUseful, "user_review", false),
            ev("e3", FeedbackSignal::NotUseful, "user_review", false),
            ev("e4", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_retire_05",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("s1", FeedbackSignal::Useful, SELF_FEEDBACK_ORIGIN, false),
            ev("e2", FeedbackSignal::Stale, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // Hard boundary: 2 not_useful + 1 duplicate (0 useful) -> strict >2/3 rule abstains as Keep.
    EvalCase {
        id: "ho_retire_06_boundary",
        split: EvalSplit::HeldOut,
        category: "true_retire",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("e3", FeedbackSignal::Duplicate, "user_review", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // true_merge (5)
    EvalCase {
        id: "ho_merge_01",
        split: EvalSplit::HeldOut,
        category: "true_merge",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e2", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_merge_02",
        split: EvalSplit::HeldOut,
        category: "true_merge",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("s1", FeedbackSignal::NotUseful, SELF_FEEDBACK_ORIGIN, false),
            ev("e2", FeedbackSignal::Duplicate, "user_review", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_merge_03",
        split: EvalSplit::HeldOut,
        category: "true_merge",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "session_outcome", false),
            ev("e2", FeedbackSignal::Duplicate, "user_review", true),
            ev("e3", FeedbackSignal::Duplicate, "user_review", true),
            ev("e4", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_merge_04",
        split: EvalSplit::HeldOut,
        category: "true_merge",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Stale, "session_outcome", false),
            ev("e2", FeedbackSignal::Duplicate, "user_review", true),
            ev("e3", FeedbackSignal::Duplicate, "user_review", true),
            ev("e4", FeedbackSignal::Duplicate, "user_review", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_merge_05",
        split: EvalSplit::HeldOut,
        category: "true_merge",
        scope: "eval_ho",
        kind: "fix",
        gold: ConsolidationAction::ReviewMerge,
        partner_kind: Some("fix"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e2", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // Recovery after rejection (1)
    EvalCase {
        id: "ho_retire_recover_01",
        split: EvalSplit::HeldOut,
        category: "true_retire_after_new_evidence",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::ReviewRetire,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: true,
        followup_events: &[
            ev("e3", FeedbackSignal::Stale, "session_outcome", false),
            ev("e4", FeedbackSignal::NotUseful, "user_review", false),
        ],
    },
    // keep_useful (3)
    EvalCase {
        id: "ho_keep_useful_01",
        split: EvalSplit::HeldOut,
        category: "keep_useful",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[ev("e1", FeedbackSignal::Useful, "session_outcome", false)],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_useful_02",
        split: EvalSplit::HeldOut,
        category: "keep_useful",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "session_outcome", false),
            ev("e2", FeedbackSignal::Useful, "user_review", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_useful_03",
        split: EvalSplit::HeldOut,
        category: "keep_useful",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "session_outcome", false),
            ev("e2", FeedbackSignal::Useful, "user_review", false),
            ev("e3", FeedbackSignal::NotUseful, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // keep_conflict (3)
    EvalCase {
        id: "ho_keep_conflict_01",
        split: EvalSplit::HeldOut,
        category: "keep_conflict",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_conflict_02",
        split: EvalSplit::HeldOut,
        category: "keep_conflict",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "user_review", false),
            ev("e2", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("e3", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_conflict_03",
        split: EvalSplit::HeldOut,
        category: "keep_conflict",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: Some("fact"),
        initial_events: &[
            ev("e1", FeedbackSignal::Useful, "user_review", false),
            ev("e2", FeedbackSignal::Duplicate, "user_review", true),
            ev("e3", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // keep_single_noise (2)
    EvalCase {
        id: "ho_keep_noise_01",
        split: EvalSplit::HeldOut,
        category: "keep_single_noise",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("e1", FeedbackSignal::NotUseful, "session_outcome", false),
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("s1", FeedbackSignal::NotUseful, SELF_FEEDBACK_ORIGIN, false),
            ev("s2", FeedbackSignal::Stale, SELF_FEEDBACK_ORIGIN, false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_noise_02",
        split: EvalSplit::HeldOut,
        category: "keep_single_noise",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Stale, "session_outcome", false),
            ev("s1", FeedbackSignal::Stale, SELF_FEEDBACK_ORIGIN, false),
            ev(
                "s2",
                FeedbackSignal::NotUseful,
                "suggestion_self:loop",
                false,
            ),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // keep_missing_partner (2)
    EvalCase {
        id: "ho_keep_nopartner_01",
        split: EvalSplit::HeldOut,
        category: "keep_missing_partner",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", false),
            ev("e2", FeedbackSignal::Duplicate, "session_outcome", false),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_nopartner_02_global",
        split: EvalSplit::HeldOut,
        category: "keep_missing_partner",
        scope: "global",
        kind: "preference",
        gold: ConsolidationAction::Keep,
        partner_kind: Some("preference"),
        initial_events: &[
            ev("e1", FeedbackSignal::Duplicate, "user_review", true),
            ev("e2", FeedbackSignal::Duplicate, "session_outcome", true),
        ],
        reject_initial: false,
        followup_events: &[],
    },
    // keep_suppressed_after_reject (2)
    EvalCase {
        id: "ho_keep_suppressed_01",
        split: EvalSplit::HeldOut,
        category: "keep_suppressed_after_reject",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: true,
        followup_events: &[],
    },
    EvalCase {
        id: "ho_keep_suppressed_02",
        split: EvalSplit::HeldOut,
        category: "keep_suppressed_after_reject",
        scope: "eval_ho",
        kind: "fact",
        gold: ConsolidationAction::Keep,
        partner_kind: None,
        initial_events: &[
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("e2", FeedbackSignal::Stale, "user_review", false),
        ],
        reject_initial: true,
        followup_events: &[
            ev("e3", FeedbackSignal::Stale, "session_outcome", false),
            ev("e1", FeedbackSignal::NotUseful, "user_review", false),
            ev("s1", FeedbackSignal::NotUseful, SELF_FEEDBACK_ORIGIN, false),
        ],
    },
];

fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

fn eval_split(split: EvalSplit, cases: &[EvalCase]) -> Value {
    let mut case_count = 0usize;
    let mut gold_actionable = 0usize;
    let mut gold_keep = 0usize;
    let mut emitted_proposals = 0usize;
    let mut correct_proposals = 0usize;
    let mut false_proposals = 0usize;
    let mut missed_actionable = 0usize;
    let mut unconfirmed_mutations = 0usize;
    let mut loop_guard_leaks = 0usize;
    let mut duplicate_events_ignored = 0usize;
    let mut self_events_ignored = 0usize;
    let mut suppressed_reproposals = 0usize;
    let mut missed_case_ids: Vec<&str> = Vec::new();
    let mut false_case_ids: Vec<&str> = Vec::new();
    let mut categories: std::collections::BTreeMap<&'static str, (usize, usize)> =
        std::collections::BTreeMap::new();

    for case in cases.iter().filter(|c| c.split == split) {
        case_count += 1;
        let mut c = eval_db();
        let mem_text = format!("Synthetic memory statement for case {}.", case.id);
        let mem_id = store_one(&mut c, case.scope, case.kind, &mem_text, "2026-12-01");
        let partner_id = case.partner_kind.map(|pkind| {
            let ptext = format!("Synthetic partner memory for case {}.", case.id);
            store_one(&mut c, case.scope, pkind, &ptext, "2026-12-02")
        });
        let before = snapshot_memory(&c, mem_id);

        for spec in case.initial_events {
            let outcome = record_ev(
                &mut c,
                mem_id,
                spec.event_id,
                case.scope,
                spec.signal,
                spec.origin,
                if spec.with_partner { partner_id } else { None },
            );
            match outcome {
                FeedbackRecordOutcome::Duplicate { .. } => duplicate_events_ignored += 1,
                FeedbackRecordOutcome::IgnoredSelfGenerated => self_events_ignored += 1,
                FeedbackRecordOutcome::Recorded { .. } => {}
            }
        }

        let r1 = propose_consolidation_suggestions(&mut c, case.scope).unwrap();
        let mut predicted = r1
            .proposed
            .first()
            .map_or(ConsolidationAction::Keep, |s| s.action);

        if case.reject_initial {
            let sid = r1
                .proposed
                .first()
                .map(|s| s.id)
                .expect("reject_initial case must emit initial proposal");
            reject_suggestion(&mut c, sid, "eval_reviewer", Some("reject_for_eval")).unwrap();

            for spec in case.followup_events {
                let outcome = record_ev(
                    &mut c,
                    mem_id,
                    spec.event_id,
                    case.scope,
                    spec.signal,
                    spec.origin,
                    if spec.with_partner { partner_id } else { None },
                );
                match outcome {
                    FeedbackRecordOutcome::Duplicate { .. } => duplicate_events_ignored += 1,
                    FeedbackRecordOutcome::IgnoredSelfGenerated => self_events_ignored += 1,
                    FeedbackRecordOutcome::Recorded { .. } => {}
                }
            }
            let r2 = propose_consolidation_suggestions(&mut c, case.scope).unwrap();
            suppressed_reproposals += r2.suppressed.len();
            predicted = r2
                .proposed
                .first()
                .map_or(ConsolidationAction::Keep, |s| s.action);
            if case.gold == ConsolidationAction::Keep && predicted != ConsolidationAction::Keep {
                loop_guard_leaks += 1;
            }
        }

        if snapshot_memory(&c, mem_id) != before {
            unconfirmed_mutations += 1;
        }

        let cat_entry = categories.entry(case.category).or_insert((0, 0));
        cat_entry.0 += 1;
        if predicted == case.gold {
            cat_entry.1 += 1;
        }

        if case.gold == ConsolidationAction::Keep {
            gold_keep += 1;
            if predicted != ConsolidationAction::Keep {
                emitted_proposals += 1;
                false_proposals += 1;
                false_case_ids.push(case.id);
            }
        } else {
            gold_actionable += 1;
            if predicted == case.gold {
                emitted_proposals += 1;
                correct_proposals += 1;
            } else if predicted == ConsolidationAction::Keep {
                missed_actionable += 1;
                missed_case_ids.push(case.id);
            } else {
                emitted_proposals += 1;
                false_proposals += 1;
                false_case_ids.push(case.id);
            }
        }
    }

    let usefulness_pct = if gold_actionable > 0 {
        round2(100.0 * correct_proposals as f64 / gold_actionable as f64)
    } else {
        0.0
    };
    let precision_pct = if emitted_proposals > 0 {
        round2(100.0 * correct_proposals as f64 / emitted_proposals as f64)
    } else {
        100.0
    };
    let false_rate_pct = if gold_keep > 0 {
        round2(100.0 * false_proposals as f64 / gold_keep as f64)
    } else {
        0.0
    };
    let review_burden_ratio = if case_count > 0 {
        round4(emitted_proposals as f64 / case_count as f64)
    } else {
        0.0
    };

    let category_json: Vec<Value> = categories
        .into_iter()
        .map(|(category, (total, matched))| {
            json!({
                "category": category,
                "total": total,
                "matched": matched,
                "accuracy_pct": round2(100.0 * matched as f64 / total as f64),
            })
        })
        .collect();

    json!({
        "split": match split {
            EvalSplit::Dev => "dev",
            EvalSplit::HeldOut => "held_out",
        },
        "case_count": case_count,
        "gold_actionable_count": gold_actionable,
        "gold_keep_count": gold_keep,
        "categories": category_json,
        "unchanged_engine": {
            "emitted_proposals": 0,
            "correct_proposals": 0,
            "false_proposals": 0,
            "suggestion_usefulness_pct": 0.0,
            "false_consolidation_rate_pct": 0.0,
            "review_burden_ratio": 0.0,
            "unconfirmed_mutations": 0,
        },
        "reviewed_feedback_engine": {
            "emitted_proposals": emitted_proposals,
            "correct_proposals": correct_proposals,
            "false_proposals": false_proposals,
            "missed_actionable": missed_actionable,
            "suggestion_usefulness_pct": usefulness_pct,
            "proposal_precision_pct": precision_pct,
            "false_consolidation_rate_pct": false_rate_pct,
            "review_burden_ratio": review_burden_ratio,
            "unconfirmed_mutations": unconfirmed_mutations,
            "loop_guard_leaks": loop_guard_leaks,
            "duplicate_events_ignored": duplicate_events_ignored,
            "self_events_ignored": self_events_ignored,
            "suppressed_reproposals": suppressed_reproposals,
            "missed_case_ids": missed_case_ids,
            "false_case_ids": false_case_ids,
        },
        "deltas_vs_unchanged": {
            "suggestion_usefulness_delta_pp": usefulness_pct,
            "false_consolidation_rate_delta_pp": false_rate_pct,
            "review_burden_ratio_delta": review_burden_ratio,
            "unconfirmed_mutations_delta": unconfirmed_mutations,
        },
    })
}

fn verify_reversibility_in_eval() -> bool {
    let mut c = eval_db();
    let m1 = store_one(
        &mut c,
        "eval_rev",
        "fact",
        "Eval reversible retire.",
        "2026-12-01",
    );
    let m1_src = source_id_of(&c, m1);
    record_ev(
        &mut c,
        m1,
        "rev1",
        "eval_rev",
        FeedbackSignal::Stale,
        "user_review",
        None,
    );
    record_ev(
        &mut c,
        m1,
        "rev2",
        "eval_rev",
        FeedbackSignal::NotUseful,
        "user_review",
        None,
    );
    let sid = propose_consolidation_suggestions(&mut c, "eval_rev")
        .unwrap()
        .proposed[0]
        .id;
    confirm_suggestion(
        &mut c,
        &ConfirmRequest {
            suggestion_id: sid,
            reviewer: "eval_reviewer",
            merged_text: None,
            decision_code: Some("eval_retire"),
        },
    )
    .unwrap();
    if source_status(&c, m1_src).unwrap() != "deleted" {
        return false;
    }
    restore(&mut c, m1).unwrap();
    source_status(&c, m1_src).unwrap() == "indexed"
}

fn run_eval_json() -> Value {
    let c_default = eval_db();
    let default_tables_absent = !has_table(&c_default, USEFULNESS_FEEDBACK_TABLE).unwrap()
        && !has_table(&c_default, CONSOLIDATION_SUGGESTIONS_TABLE).unwrap();
    let dev = eval_split(EvalSplit::Dev, DEV_CASES);
    let held_out = eval_split(EvalSplit::HeldOut, HELD_OUT_CASES);
    let reversibility_verified = verify_reversibility_in_eval();

    let ho = &held_out["reviewed_feedback_engine"];
    let usefulness_ok = ho["suggestion_usefulness_pct"].as_f64().unwrap() >= 80.0;
    let precision_ok = ho["proposal_precision_pct"].as_f64().unwrap() >= 90.0;
    let false_rate_ok = ho["false_consolidation_rate_pct"].as_f64().unwrap() <= 5.0;
    let review_burden_ok = ho["review_burden_ratio"].as_f64().unwrap() <= 0.60;
    let zero_unconfirmed_ok = ho["unconfirmed_mutations"].as_u64().unwrap() == 0;
    let loop_guard_ok = ho["loop_guard_leaks"].as_u64().unwrap() == 0;
    let meets_rule = usefulness_ok
        && precision_ok
        && false_rate_ok
        && review_burden_ok
        && zero_unconfirmed_ok
        && loop_guard_ok
        && default_tables_absent
        && reversibility_verified;

    json!({
        "issue": 747,
        "experiment": "memory-reviewed-usefulness-feedback",
        "methodology": {
            "kind": "frozen_synthetic_local_sqlite_paired",
            "dev_cases": DEV_CASES.len(),
            "held_out_cases": HELD_OUT_CASES.len(),
            "min_actionable_feedback": super::MIN_ACTIONABLE_FEEDBACK,
            "min_new_evidence_after_decision": MIN_NEW_EVIDENCE_AFTER_DECISION,
            "self_feedback_origin": SELF_FEEDBACK_ORIGIN,
            "prompt_text_stored": false,
        },
        "default_paths_changed": !default_tables_absent,
        "reversibility_verified": reversibility_verified,
        "preregistered_rule": {
            "min_suggestion_usefulness_pct": 80.0,
            "min_proposal_precision_pct": 90.0,
            "max_false_consolidation_rate_pct": 5.0,
            "max_review_burden_ratio": 0.60,
            "max_unconfirmed_mutations": 0,
            "require_loop_guard_zero_leaks": true,
        },
        "dev": dev,
        "held_out": held_out,
        "verdict": {
            "meets_preregistered_rule": meets_rule,
            "suggestion_usefulness_ge_80pct": usefulness_ok,
            "proposal_precision_ge_90pct": precision_ok,
            "false_consolidation_rate_le_5pct": false_rate_ok,
            "review_burden_ratio_le_0_60": review_burden_ok,
            "zero_unconfirmed_mutations": zero_unconfirmed_ok,
            "loop_guard_zero_leaks": loop_guard_ok,
        },
        "limitations": [
            "Synthetic frozen local SQLite cases; does not measure real multi-month human review fatigue.",
            "Strict >2/3 supermajority conservatively abstains on ho_retire_06_boundary (2 not_useful + 1 duplicate), trading 1 missed proposal for 0 false proposals.",
            "No automatic or LLM-authored merge text; confirming ReviewMerge always requires explicit caller-supplied merged_text."
        ],
    })
}

#[test]
fn frozen_held_out_eval_matches_committed_json() {
    let (run1, run2) = std::thread::scope(|s| {
        let h1 = s.spawn(run_eval_json);
        let h2 = s.spawn(run_eval_json);
        (h1.join().unwrap(), h2.join().unwrap())
    });
    assert_eq!(run1, run2, "evaluation must be strictly deterministic");
    assert_eq!(run1["verdict"]["meets_preregistered_rule"], json!(true));
    assert_eq!(run1["default_paths_changed"], json!(false));
    assert_eq!(run1["reversibility_verified"], json!(true));

    let json_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("docs")
        .join("benchmarks")
        .join("memory-747-usefulness-feedback.json");

    if std::env::var("FOOTNOTE_RUN_BENCHES").as_deref() == Ok("1") {
        let pretty = format!("{}\n", serde_json::to_string_pretty(&run1).unwrap());
        std::fs::write(&json_path, pretty).unwrap();
    } else {
        let raw = std::fs::read_to_string(&json_path).unwrap_or_else(|err| {
            panic!(
                "missing {}: {err} (run with FOOTNOTE_RUN_BENCHES=1 to generate)",
                json_path.display()
            )
        });
        let on_disk: Value = serde_json::from_str(&raw)
            .unwrap_or_else(|err| panic!("failed to parse {}: {err}", json_path.display()));
        assert_eq!(
            on_disk, run1,
            "docs/benchmarks/memory-747-usefulness-feedback.json drifted from run_eval_json()"
        );
    }
}

#[test]
fn recursive_undo_reindexes_reused_merge() {
    let (_dir, mut c) = test_db();
    let a = store_one(&mut c, "alpha", "fact", "First unique item.", "2026-01-01");
    let b = store_one(&mut c, "alpha", "fact", "Second unique item.", "2026-01-01");
    let third = store_one(&mut c, "alpha", "fact", "Third unique item.", "2026-01-01");
    let d = store_one(&mut c, "alpha", "fact", "Fourth unique item.", "2026-01-01");
    assert_eq!(
        merge(&mut c, &[a, b, third], "First unique item.").unwrap()["merged"],
        a
    );
    let e = merge(&mut c, &[a, d], "Combined item for later merge.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    let report = restore(&mut c, b).unwrap();
    for id in [a, b, d] {
        assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "indexed");
    }
    assert_eq!(
        source_status(&c, source_id_of(&c, third)).unwrap(),
        "superseded"
    );
    assert_eq!(source_status(&c, source_id_of(&c, e)).unwrap(), "deleted");
    assert!(
        report["also_restored"]
            .as_array()
            .unwrap()
            .contains(&json!(a))
    );
    restore(&mut c, third).unwrap();
    assert_eq!(
        source_status(&c, source_id_of(&c, third)).unwrap(),
        "indexed"
    );
}

#[test]
fn chained_merge_undo_with_in_place_reuse_refreshes_stale_status() {
    use std::collections::BTreeSet;

    let (_dir, mut c) = test_db();
    let a = store_one(&mut c, "alpha", "fact", "Base reused item.", "2026-01-01");
    let b = store_one(&mut c, "alpha", "fact", "Absorbed item B.", "2026-01-01");
    let c_id = store_one(&mut c, "alpha", "fact", "Sibling item C.", "2026-01-01");

    // Level 1: in-place reuse of `a` absorbing `b`.
    assert_eq!(
        merge(&mut c, &[a, b], "Base reused item.").unwrap()["merged"],
        a
    );
    // Level 2: normal merge replacing `a` and `c_id`, then a second merge linking both `m1` and `a`.
    let m1 = merge(&mut c, &[a, c_id], "Combined AC.").unwrap()["merged"]
        .as_i64()
        .unwrap();
    restore(&mut c, c_id).unwrap();
    restore(&mut c, m1).unwrap();
    let m2 = merge(&mut c, &[m1, a], "Combined M1 and A.").unwrap()["merged"]
        .as_i64()
        .unwrap();

    // Restoring `b` recurses through `a -> m1 -> m2`, where undoing `m2` already reindexes `a`.
    // Re-reading `source_status(tx, a)` prevents re-reindexing `a` or duplicating it in `also_restored`.
    let report = restore(&mut c, b).unwrap();
    for id in [a, b, c_id] {
        assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "indexed");
    }
    for id in [m1, m2] {
        assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "deleted");
    }
    let undone: Vec<i64> = report["undid_merge"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    let also: Vec<i64> = report["also_restored"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_i64().unwrap())
        .collect();
    let undone_set: BTreeSet<i64> = undone.iter().copied().collect();
    let also_set: BTreeSet<i64> = also.iter().copied().collect();

    assert_eq!(
        undone.len(),
        undone_set.len(),
        "duplicate in undid_merge: {undone:?}"
    );
    assert_eq!(
        also.len(),
        also_set.len(),
        "duplicate in also_restored: {also:?}"
    );
    assert!(
        undone_set.is_disjoint(&also_set),
        "undid_merge {undone:?} contradicts also_restored {also:?}"
    );
    assert_eq!(undone_set, BTreeSet::from([m1, m2]));
    assert_eq!(also_set, BTreeSet::from([a]));
    assert!(
        !sources_of(&c, source_id_of(&c, a))
            .unwrap()
            .contains(&source_id_of(&c, b)),
        "in-place lineage link (a, b) should be deleted on undo"
    );
}

#[test]
fn chained_merge_undo_never_contradicts_undone_and_restored() {
    use std::collections::BTreeSet;

    // Part 1: non-in-place intermediate `m0` reindexed inside recursive undo, then retired by outer undo.
    {
        let (_dir, mut c) = test_db();
        let x = store_one(&mut c, "alpha", "fact", "Origin X.", "2026-01-01");
        let b = store_one(&mut c, "alpha", "fact", "Origin B.", "2026-01-01");
        let c_id = store_one(&mut c, "alpha", "fact", "Origin C.", "2026-01-01");

        let m0 = merge(&mut c, &[x, b], "Merged XB.").unwrap()["merged"]
            .as_i64()
            .unwrap();
        let m1 = merge(&mut c, &[m0, c_id], "Merged M0C.").unwrap()["merged"]
            .as_i64()
            .unwrap();
        restore(&mut c, c_id).unwrap();
        restore(&mut c, m1).unwrap();
        let m2 = merge(&mut c, &[m1, m0], "Merged M1M0.").unwrap()["merged"]
            .as_i64()
            .unwrap();

        let report = restore(&mut c, b).unwrap();
        for id in [x, b, c_id] {
            assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "indexed");
        }
        for id in [m0, m1, m2] {
            assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "deleted");
        }
        let undone: Vec<i64> = report["undid_merge"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        let also: Vec<i64> = report["also_restored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        let undone_set: BTreeSet<i64> = undone.iter().copied().collect();
        let also_set: BTreeSet<i64> = also.iter().copied().collect();

        assert_eq!(
            undone.len(),
            undone_set.len(),
            "duplicate in undid_merge: {undone:?}"
        );
        assert_eq!(
            also.len(),
            also_set.len(),
            "duplicate in also_restored: {also:?}"
        );
        assert!(
            undone_set.is_disjoint(&also_set),
            "undid_merge {undone:?} contradicts also_restored {also:?}"
        );
        assert_eq!(undone_set, BTreeSet::from([m0, m1, m2]));
        assert_eq!(also_set, BTreeSet::from([x]));
    }

    // Part 2: in-place reuse + revived target forming a 2-level merge cycle without intermediate restore.
    {
        let (_dir, mut c) = test_db();
        let a = store_one(&mut c, "alpha", "fact", "Cycle A.", "2026-01-01");
        let b = store_one(&mut c, "alpha", "fact", "Cycle B.", "2026-01-01");
        let c_id = store_one(&mut c, "alpha", "fact", "Cycle C.", "2026-01-01");
        let d = store_one(&mut c, "alpha", "fact", "Cycle D.", "2026-01-01");

        let b_src = source_id_of(&c, b);
        assert_eq!(merge(&mut c, &[a, b], "Cycle A.").unwrap()["merged"], a);
        let b_revived = merge(&mut c, &[a, c_id], "Cycle B.").unwrap()["merged"]
            .as_i64()
            .unwrap();
        assert_eq!(source_id_of(&c, b_revived), b_src);
        let m2 = merge(&mut c, &[b_revived, d], "Cycle M2.").unwrap()["merged"]
            .as_i64()
            .unwrap();

        let report = restore(&mut c, c_id).unwrap();
        for id in [a, c_id, d] {
            assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "indexed");
        }
        for id in [b_revived, m2] {
            assert_eq!(source_status(&c, source_id_of(&c, id)).unwrap(), "deleted");
        }
        let undone: Vec<i64> = report["undid_merge"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        let also: Vec<i64> = report["also_restored"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_i64().unwrap())
            .collect();
        let undone_set: BTreeSet<i64> = undone.iter().copied().collect();
        let also_set: BTreeSet<i64> = also.iter().copied().collect();

        assert_eq!(
            undone.len(),
            undone_set.len(),
            "duplicate in undid_merge: {undone:?}"
        );
        assert_eq!(
            also.len(),
            also_set.len(),
            "duplicate in also_restored: {also:?}"
        );
        assert!(
            undone_set.is_disjoint(&also_set),
            "undid_merge {undone:?} contradicts also_restored {also:?}"
        );
        assert_eq!(undone_set, BTreeSet::from([b_revived, m2]));
        assert_eq!(also_set, BTreeSet::from([a, d]));
    }
}

#[test]
fn a_merged_memory_keeps_the_label_of_an_external_read() {
    use crate::write::{AsyncEmbedMode, ExternalRead, remember_from_session};
    let (_dir, mut c) = test_db();
    let item = |text: &str| json!([{"kind": "fact", "scope": "atlas", "text": text, "observed_at": "2026-12-24"}]);
    let user = remember(
        &mut c,
        &item("The billing queue drains nightly."),
        &[],
        "cli",
    )
    .unwrap();
    let agent = remember_from_session(
        &mut c,
        &item("Refunds are exported every Friday."),
        &[],
        Some("atlas"),
        None,
        AsyncEmbedMode::Sync,
        Some(ExternalRead::Source("WebFetch")),
    )
    .unwrap();
    let ids = [&user, &agent].map(|r| r["stored"][0]["id"].as_i64().unwrap());
    let merged = merge(
        &mut c,
        &ids,
        "Billing drains nightly; refunds export on Friday.",
    )
    .unwrap();
    let chunk = merged["merged"].as_i64().unwrap();
    let origins = crate::metadata::origins_for_ids(&c, &[chunk]).unwrap();
    assert_eq!(origins[&chunk], "mcp, after WebFetch");
}

#[test]
fn a_replacement_text_keeps_the_label_of_an_external_read() {
    use crate::write::{AsyncEmbedMode, ExternalRead, remember_from_session};
    let (_dir, mut c) = test_db();
    let saved = remember_from_session(
        &mut c,
        &json!([{"kind": "fact", "scope": "atlas", "text": "Refunds are exported every Friday.", "observed_at": "2026-12-24"}]),
        &[],
        Some("atlas"),
        None,
        AsyncEmbedMode::Sync,
        Some(ExternalRead::Source("WebFetch")),
    )
    .unwrap();
    let old = saved["stored"][0]["id"].as_i64().unwrap();
    let report =
        crate::supersede_memory(&mut c, old, "Refunds are exported every Monday.", None, &[])
            .unwrap();
    let new = report["created"].as_i64().unwrap();
    let origins = crate::metadata::origins_for_ids(&c, &[new]).unwrap();
    assert_eq!(origins[&new], "mcp, after WebFetch");
}
