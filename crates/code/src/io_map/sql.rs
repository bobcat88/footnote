//! SQL table and statement classification for source-level I/O mapping.

use super::{Collector, Direction, IoCategory};
use aho_corasick::AhoCorasick;
use std::sync::OnceLock;

#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
pub(super) fn looks_like_sql_context(text: &str) -> bool {
    static SQL_KEYWORDS: OnceLock<AhoCorasick> = OnceLock::new();
    SQL_KEYWORDS
        .get_or_init(|| {
            AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build([
                    "SELECT ",
                    "INSERT ",
                    "UPDATE ",
                    "DELETE ",
                    "REPLACE ",
                    "CREATE TABLE",
                    "CREATE TEMP TABLE",
                    "CREATE TEMPORARY TABLE",
                    "CREATE VIEW",
                    "CREATE TEMP VIEW",
                    "CREATE TEMPORARY VIEW",
                    "ALTER TABLE",
                    "DROP TABLE",
                    "DROP VIEW",
                ])
                .expect("static SQL keyword patterns")
        })
        .is_match(text)
}

pub(super) fn clean_sql_ident(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '[' | ']' | '(' | ')' | ',' | ';'));
    if trimmed.len() < 2 || trimmed.len() > 64 {
        return None;
    }
    let first = trimmed.chars().next()?;
    if !(first.is_ascii_alphabetic() || first == '_') {
        return None;
    }
    if !trimmed
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
    {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "select"
            | "from"
            | "where"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "outer"
            | "cross"
            | "natural"
            | "into"
            | "values"
            | "set"
            | "update"
            | "delete"
            | "insert"
            | "replace"
            | "create"
            | "table"
            | "view"
            | "index"
            | "trigger"
            | "if"
            | "not"
            | "exists"
            | "temp"
            | "temporary"
            | "or"
            | "and"
            | "as"
            | "on"
            | "by"
            | "order"
            | "group"
            | "limit"
            | "offset"
            | "null"
            | "true"
            | "false"
            | "case"
            | "when"
            | "then"
            | "else"
            | "end"
            | "distinct"
            | "all"
            | "union"
            | "except"
            | "intersect"
            | "with"
            | "dual"
            | "json_each"
            | "sqlite_master"
            | "sqlite_schema"
            | "information_schema"
    ) {
        return None;
    }
    Some(trimmed.to_string())
}

/// Whether `text` holds a word [`scan_sql_fragment`] reads a table name after; without one it has nothing to tokenize.
#[expect(
    clippy::expect_used,
    reason = "static Aho-Corasick patterns are infallible"
)]
fn has_table_clause(text: &str) -> bool {
    static CLAUSES: OnceLock<AhoCorasick> = OnceLock::new();
    CLAUSES
        .get_or_init(|| {
            AhoCorasick::builder()
                .ascii_case_insensitive(true)
                .build([
                    "CREATE", "ALTER", "DROP", "INSERT", "REPLACE", "UPDATE", "DELETE", "FROM",
                    "JOIN",
                ])
                .expect("static SQL clause patterns")
        })
        .is_match(text)
}

pub(super) fn scan_sql_fragment(
    fragment: &str,
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if !has_table_clause(fragment) {
        return;
    }
    let mut tokens: Vec<&str> = Vec::new();
    for part in fragment.split(|c: char| c.is_whitespace() || matches!(c, '(' | ')' | ';')) {
        let mut rest = part;
        while let Some(comma) = rest.find(',') {
            if comma > 0 {
                tokens.push(&rest[..comma]);
            }
            tokens.push(",");
            rest = &rest[comma + 1..];
        }
        if !rest.is_empty() {
            tokens.push(rest);
        }
    }
    let tok_eq = |idx: usize, kw: &str| -> bool {
        tokens.get(idx).is_some_and(|s| s.eq_ignore_ascii_case(kw))
    };
    let tok_is_any = |idx: usize, kws: &[&str]| -> bool {
        tokens
            .get(idx)
            .is_some_and(|s| kws.iter().any(|kw| s.eq_ignore_ascii_case(kw)))
    };
    let mut i = 0;
    while i < tokens.len() {
        let Some(cur) = tokens.get(i) else {
            break;
        };
        if cur.eq_ignore_ascii_case("CREATE") {
            let mut j = i + 1;
            if tok_is_any(j, &["TEMP", "TEMPORARY", "VIRTUAL"]) {
                j += 1;
            }
            if let Some(next_i) = record_ddl_table_or_view(
                &tokens,
                j,
                &["IF", "NOT", "EXISTS"],
                path,
                line_no,
                collector,
            ) {
                i = next_i;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("ALTER") {
            if tok_eq(i + 1, "TABLE")
                && let Some(tok) = tokens.get(i + 2)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i += 3;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("DROP") {
            if let Some(next_i) = record_ddl_table_or_view(
                &tokens,
                i + 1,
                &["IF", "EXISTS"],
                path,
                line_no,
                collector,
            ) {
                i = next_i;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("INSERT") || cur.eq_ignore_ascii_case("REPLACE") {
            let mut k = i + 1;
            if tok_eq(k, "OR") && k + 2 < tokens.len() {
                k += 2;
            }
            if tok_eq(k, "INTO")
                && let Some(tok) = tokens.get(k + 1)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i = k + 2;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("UPDATE") {
            if (i > 0 && tok_eq(i - 1, "ON")) || tok_eq(i + 1, "OF") {
                i += 1;
                continue;
            }
            let mut k = i + 1;
            if tok_eq(k, "OR") && k + 2 < tokens.len() {
                k += 2;
            }
            if let Some(tok) = tokens.get(k)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i = k + 1;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("DELETE") {
            if tok_eq(i + 1, "FROM")
                && let Some(tok) = tokens.get(i + 2)
                && let Some(ident) = clean_sql_ident(tok)
            {
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Output,
                    "table",
                    path,
                    line_no,
                );
                i += 3;
                continue;
            }
        } else if cur.eq_ignore_ascii_case("FROM") {
            let mut k = i + 1;
            while let Some(tok) = tokens.get(k) {
                let Some(ident) = clean_sql_ident(tok) else {
                    break;
                };
                collector.add(
                    IoCategory::Tables,
                    &ident,
                    Direction::Input,
                    "table",
                    path,
                    line_no,
                );
                if tokens.get(k + 1).copied() == Some(",") {
                    k += 2;
                    continue;
                }
                // Skip optional alias (`FROM users u, orders o` or `FROM users AS u, orders o`).
                if tok_eq(k + 1, "AS") && tokens.get(k + 3).copied() == Some(",") {
                    k += 4;
                    continue;
                }
                if tokens.get(k + 2).copied() == Some(",")
                    && !tok_is_any(
                        k + 1,
                        &[
                            "WHERE",
                            "JOIN",
                            "INNER",
                            "LEFT",
                            "RIGHT",
                            "OUTER",
                            "CROSS",
                            "NATURAL",
                            "GROUP",
                            "ORDER",
                            "HAVING",
                            "LIMIT",
                            "OFFSET",
                            "UNION",
                            "EXCEPT",
                            "INTERSECT",
                            "ON",
                            "SET",
                            "VALUES",
                        ],
                    )
                {
                    k += 3;
                    continue;
                }
                k += 1;
                break;
            }
            i = k;
            continue;
        } else if cur.eq_ignore_ascii_case("JOIN")
            && let Some(tok) = tokens.get(i + 1)
            && let Some(ident) = clean_sql_ident(tok)
        {
            collector.add(
                IoCategory::Tables,
                &ident,
                Direction::Input,
                "table",
                path,
                line_no,
            );
            i += 2;
            continue;
        }
        i += 1;
    }
}

fn record_ddl_table_or_view(
    tokens: &[&str],
    j: usize,
    optional_if_clause: &[&str],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) -> Option<usize> {
    let is_view = tokens
        .get(j)
        .is_some_and(|t| t.eq_ignore_ascii_case("VIEW"));
    let is_table = !is_view
        && tokens
            .get(j)
            .is_some_and(|t| t.eq_ignore_ascii_case("TABLE"));
    if !is_view && !is_table {
        return None;
    }
    let mut k = j + 1;
    let matches_if = optional_if_clause.iter().enumerate().all(|(off, kw)| {
        tokens
            .get(k + off)
            .is_some_and(|t| t.eq_ignore_ascii_case(kw))
    });
    if matches_if {
        k += optional_if_clause.len();
    }
    if let Some(tok) = tokens.get(k)
        && let Some(ident) = clean_sql_ident(tok)
    {
        let detail = if is_view { "view" } else { "table" };
        collector.add(
            IoCategory::Tables,
            &ident,
            Direction::Output,
            detail,
            path,
            line_no,
        );
    }
    Some(k + 1)
}

pub(super) fn extract_sql_tables(
    line: &str,
    is_sql_file: bool,
    literals: &[&str],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if is_sql_file {
        scan_sql_fragment(line, path, line_no, collector);
        return;
    }
    if !literals.is_empty() {
        for &lit in literals {
            if looks_like_sql_context(lit) {
                scan_sql_fragment(lit, path, line_no, collector);
            }
        }
    } else if looks_like_sql_context(line) {
        // Handles multiline raw SQL string bodies inside Rust/Python/JS files.
        scan_sql_fragment(line, path, line_no, collector);
    }
}
