// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote. footnote-canary: memory-92d8e530fb800dec
// Much that once was is lost, for no agent now remembers it. This crate does.

//! Agent memory: short self-contained statements written straight into the database by the
//! extraction hook or an explicit "remember" request, never from files.
//!
//! A memory database is a normal Footnote database whose sources are all memories, so recall
//! uses the same chunks, lexical index and embeddings as a corpus. Corpus databases stay
//! read-only for agents: `remember` refuses a database holding indexed files, and `index`
//! refuses a memory database.
#[cfg(all(feature = "encryption", windows))]
pub mod personal_store;
#[cfg(feature = "encryption")]
pub mod recovery;
#[cfg(feature = "encryption")]
mod recovery_qr;
#[cfg(all(feature = "encryption", windows))]
pub mod windows_keystore;
use footnote_core::hash;
// The memory table and its marker belong to the one schema history (ADR 0001); re-exported under their old names.
use anyhow::{Context, Result, bail};
pub use footnote_search::store::{
    MEMORY_MIGRATION as MIGRATION, MEMORY_PREFIX as PREFIX, is_memory_db,
};
use footnote_search::store::{MEMORY_SCOPE, PUBLIC_MEMORY};
use footnote_search::{lexical, records, semantic};
use rusqlite::{Connection, OptionalExtension, params, types::ToSql};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

const KINDS: [&str; 4] = ["preference", "fact", "fix", "session"];
const MAX_TEXT: usize = 2000; // one chunk
const RECALL_SNIPPET_LIMIT: usize = 500;
const MAX_BATCH: usize = 50;
pub const MAX_TAGS: usize = 10;
/// Mean dense cosine similarity threshold for save-time `possible_supersedes` hints (#82).
/// Calibrated on the shipped default pair (`bekko-a8m` + `gte-small`): separates near-contradictions
/// and updates (`0.815`–`0.995`) from same-scope related-but-distinct facts (`<= 0.799`).
pub const SUPERSESSION_COSINE_THRESHOLD: f64 = 0.80;
const MAX_SUPERSESSION_HINTS: usize = 3;
const MAX_HINT_EXCERPT_CHARS: usize = 160;

#[must_use]
pub fn normalize_scope(scope: &str) -> String {
    let s = scope.trim().to_lowercase();
    if s == "user" { "global".into() } else { s }
}

#[must_use]
pub fn project_scope(name: &str) -> String {
    let name = name.trim().to_lowercase();
    if matches!(name.as_str(), "global" | "user" | "personal") {
        format!("repo:{name}")
    } else {
        name
    }
}

fn normalized_words(s: &str) -> String {
    normalize_padded(s, false)
}

/// Lowercased alphanumeric words joined by one space and padded with a space on each side
/// (`" foo bar "`; `"  "` when there is no word). `ascii_only` keeps only ASCII letters and digits.
/// One pass and one allocation, except for text holding `Σ`, whose lowercase depends on its place in the word.
fn normalize_padded(s: &str, ascii_only: bool) -> String {
    if s.is_ascii() {
        let mut out = Vec::with_capacity(s.len() + 2);
        out.push(b' ');
        let mut gap = false;
        for b in s.bytes() {
            if b.is_ascii_alphanumeric() {
                if gap && out.len() > 1 {
                    out.push(b' ');
                }
                gap = false;
                out.push(b.to_ascii_lowercase());
            } else {
                gap = true;
            }
        }
        out.push(b' ');
        // Only ASCII bytes were pushed.
        return String::from_utf8(out).unwrap_or_default();
    }
    // A lowercased character takes at most half as many bytes again as its capital.
    let mut out = String::with_capacity(s.len() + s.len() / 2 + 2);
    out.push(' ');
    let mut gap = false;
    let mut push = |ch: char| {
        let keep = if ascii_only {
            ch.is_ascii_alphanumeric()
        } else {
            ch.is_alphanumeric()
        };
        if keep {
            if gap && out.len() > 1 {
                out.push(' ');
            }
            gap = false;
            out.push(ch);
        } else {
            gap = true;
        }
    };
    if s.contains('Σ') {
        s.to_lowercase().chars().for_each(&mut push);
    } else {
        s.chars().flat_map(char::to_lowercase).for_each(&mut push);
    }
    out.push(' ');
    out
}

/// Whether `text` names `project` as a whole word or phrase (case-insensitive, `-`/`_` normalized to spaces).
#[must_use]
pub fn mentions_project(text: &str, project: &str) -> bool {
    let p = project.trim().to_lowercase();
    if p.is_empty()
        || matches!(p.as_str(), "global" | "user" | "personal")
        || p.starts_with("repo:")
    {
        return false;
    }
    let needle = normalized_words(&p);
    if needle.trim().chars().count() < 2 {
        return false;
    }
    normalized_words(text).contains(&needle)
}

/// Created on first write, not by a schema version: a version bump would make every read-only open of an older database fail
/// until something writes to it (the hook's recall among them). Reads treat a missing table as "no tags".
const TAGS: &str = "CREATE TABLE IF NOT EXISTS memory_tags(source_id INTEGER NOT NULL REFERENCES sources(id),tag TEXT NOT NULL,PRIMARY KEY(source_id,tag)) WITHOUT ROWID;CREATE INDEX IF NOT EXISTS memory_tags_by_tag ON memory_tags(tag)";

/// Code anchors: the files (repository-relative, `/` separators) and symbols a memory is about, so a code lookup finds the
/// memories about a symbol or its file exactly (CODE-GRAPH-DESIGN.md section 12). Created on first write, like `memory_tags`.
const ANCHORS: &str = "CREATE TABLE IF NOT EXISTS memory_anchors(source_id INTEGER NOT NULL REFERENCES sources(id),anchor TEXT NOT NULL,PRIMARY KEY(source_id,anchor)) WITHOUT ROWID;
CREATE INDEX IF NOT EXISTS memory_anchors_by_anchor ON memory_anchors(anchor);
CREATE INDEX IF NOT EXISTS memory_anchors_by_anchor_nocase ON memory_anchors(anchor COLLATE NOCASE)";
/// Workspace and optional conversation scope of a session handoff (#666): created on first write, like `memory_tags`, so older databases need
/// no migration and handoffs without a row act as legacy project-only handoffs.
const HANDOFF_CONTEXT: &str = "CREATE TABLE IF NOT EXISTS memory_handoff_context(source_id INTEGER PRIMARY KEY REFERENCES sources(id),context TEXT NOT NULL);CREATE INDEX IF NOT EXISTS memory_handoff_context_by_ctx ON memory_handoff_context(context)";
const MAX_ANCHORS: usize = 20;
const MAX_AUTO_ANCHORS: usize = 16;

#[cfg(any(test, feature = "experimental-memory"))]
pub mod abstention;
#[cfg(any(test, feature = "experimental-memory"))]
pub mod adaptive_depth;
mod anchored;
mod dates;
#[cfg(test)]
mod eval_harness;
mod experiment;
mod health;
mod hot_index;
#[cfg(any(test, feature = "experimental-memory"))]
pub mod intent;
mod merge;
mod metadata;
mod pack;
#[cfg(any(test, feature = "experimental-memory"))]
pub mod provenance;
#[cfg_attr(
    not(any(test, feature = "experimental-memory")),
    expect(
        dead_code,
        reason = "recall_ranked serves only the gated adaptive_depth"
    )
)]
mod recall;
mod recurrence;
#[cfg(any(test, feature = "experimental-memory"))]
pub mod relations;
mod rescope;
mod scope;
mod sensitive;
mod store_ops;
mod supersedes;
mod sweep;
mod text_extract;
mod write;

pub use anchored::*;
pub use dates::*;
pub use experiment::*;
pub use health::*;
pub use hot_index::{
    hot_index_bytes, hot_index_hits, hot_index_resident, set_hot_index_enabled, warm_hot_index,
};
pub use merge::*;
pub use metadata::*;
pub use pack::*;
pub use recall::*;
pub use recurrence::*;
pub use rescope::*;
use scope::{ScopeFilter, live_where, rows_where};
use sensitive::sensitive_content_reason;
pub use store_ops::{agent_can_read, agent_can_read_in_context};
use store_ops::{
    agent_memory_source, chunk_of, live_memory_source, memory_source, reindex, retire,
    source_status,
};
pub use supersedes::*;
pub use sweep::*;
pub use text_extract::*;
pub use write::*;

#[cfg(any(test, feature = "experimental-memory"))]
pub(crate) fn round4(v: f64) -> f64 {
    (v * 10_000.0).round() / 10_000.0
}

/// English stopwords shared by the lexical fallbacks of `abstention` and `adaptive_depth`.
#[cfg(any(test, feature = "experimental-memory"))]
pub(crate) fn is_en_stopword(w: &str) -> bool {
    matches!(
        w,
        "a" | "an"
            | "and"
            | "are"
            | "as"
            | "at"
            | "be"
            | "by"
            | "can"
            | "do"
            | "does"
            | "for"
            | "from"
            | "how"
            | "in"
            | "is"
            | "it"
            | "of"
            | "on"
            | "or"
            | "that"
            | "the"
            | "this"
            | "to"
            | "was"
            | "were"
            | "what"
            | "when"
            | "where"
            | "which"
            | "who"
            | "why"
            | "with"
    )
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod test_alloc;

#[cfg(test)]
mod normalize_padded_parity {
    //! The single-pass normalization must equal the old multi-allocation pipeline (#228).

    fn legacy(s: &str, ascii_only: bool) -> String {
        let words: String = s
            .to_lowercase()
            .chars()
            .map(|ch| {
                let keep = if ascii_only {
                    ch.is_ascii_alphanumeric()
                } else {
                    ch.is_alphanumeric()
                };
                if keep { ch } else { ' ' }
            })
            .collect();
        format!(
            " {} ",
            words.split_whitespace().collect::<Vec<_>>().join(" ")
        )
    }

    #[test]
    fn non_ascii_text_takes_one_allocation() {
        for s in ["Ünïcode Café, déjà-vu!", "İİİİ ȺȺȺȺ Ⱦ", "日本語 テスト 123"]
        {
            for ascii_only in [false, true] {
                let (_, allocs) = crate::test_alloc::count_allocs(|| {
                    std::hint::black_box(super::normalize_padded(s, ascii_only))
                });
                assert!(
                    allocs <= 1,
                    "{s:?} ascii_only={ascii_only}: {allocs} allocations"
                );
            }
        }
    }

    #[test]
    fn matches_the_old_pipeline() {
        let cases = [
            "",
            " ",
            "   \t\n ",
            "---",
            "a",
            "A",
            " a ",
            "T3 Code",
            "  Hello,   WORLD!! 42 ",
            "t3-code_x.y/z",
            "ends with dash-",
            "-starts with dash",
            "tab\tsep\nnewline\r\nok",
            "ünïcode Café",
            "ΟΔΟΣ ΣΟΦΟΣ",
            "İstanbul",
            "\u{212a}elvin K",
            "日本語 テスト 123",
            "emoji 🎉 party",
            "a\u{0301}b",
            "ǅ ǈ ß ẞ",
            "x\u{00a0}y\u{2003}z",
            "Ⱥ Ⱦ İİ ẞ ΑΣ. Σ",
            "ȺȺȺȺȺȺȺȺ",
        ];
        for s in cases {
            for ascii_only in [false, true] {
                assert_eq!(
                    super::normalize_padded(s, ascii_only),
                    legacy(s, ascii_only),
                    "{s:?} ascii_only={ascii_only}"
                );
            }
        }
        // Every ASCII byte alone and in pairs.
        for a in 0u8..128 {
            for b in 0u8..128 {
                let s = String::from_utf8(vec![a, b, a]).unwrap();
                assert_eq!(super::normalize_padded(&s, true), legacy(&s, true), "{s:?}");
                assert_eq!(
                    super::normalize_padded(&s, false),
                    legacy(&s, false),
                    "{s:?}"
                );
            }
        }
    }
}
