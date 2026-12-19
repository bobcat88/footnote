//! JCL DD, COBOL EXEC CICS, and COBOL EXEC SQL I/O extractors.

use super::source::line_in_ranges;
use super::sql::clean_sql_ident;
use super::{Collector, Direction, IoCategory};
use crate::ts;

pub(super) fn scan_jcl_dd_io(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    for item in ts::jcl::jcl_dd_datasets(text) {
        if !line_in_ranges(item.line, ranges) {
            continue;
        }
        let dir = match item.disp.as_deref() {
            Some("NEW" | "MOD") => Direction::Output,
            _ => Direction::Input,
        };
        let detail = if item.dd_name.is_empty() {
            "jcl:dd".to_string()
        } else {
            format!("jcl:dd:{}", item.dd_name)
        };
        collector.add(IoCategory::Files, &item.dsn, dir, &detail, path, item.line);
    }
}

/// Extracts `EXEC CICS` files, maps, queues, transids and `EXEC SQL` tables from COBOL sources (#291).
pub(super) fn scan_cobol_exec_io(
    text: &str,
    path: &str,
    ranges: Option<&[(usize, usize)]>,
    collector: &mut Collector,
) {
    for block in ts::cobol::exec_blocks(text) {
        if let Some(rs) = ranges
            && !rs
                .iter()
                .any(|&(s, e)| block.start_line <= e && block.end_line >= s)
        {
            continue;
        }
        match block.kind {
            ts::cobol::ExecKind::Cics => {
                scan_cobol_cics_io(&block.toks, path, block.start_line, collector)
            }
            ts::cobol::ExecKind::Sql => {
                scan_cobol_sql_io(&block.toks, path, block.start_line, collector)
            }
        }
    }
}

fn cics_arg_value(toks: &[ts::cobol::ExecTok]) -> String {
    if let [only] = toks {
        return only.up.trim().to_string();
    }
    let mut out = String::new();
    for t in toks {
        if t.is_other || out.ends_with("(") || out.ends_with(".") {
            out.push_str(t.up.trim());
        } else {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(t.up.trim());
        }
    }
    out
}

fn scan_cobol_cics_io(
    toks: &[ts::cobol::ExecTok],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    let Some(first) = toks.first().filter(|t| t.is_word) else {
        return;
    };
    let verb_up = first.up.as_str();
    let detail = format!("cics:{}", verb_up.to_ascii_lowercase());
    let mut k = 1;
    while k + 2 < toks.len() {
        if toks[k].is_word
            && matches!(
                toks[k].up.as_str(),
                "FILE" | "DATASET" | "MAP" | "QUEUE" | "TRANSID"
            )
            && toks[k + 1].is_other
            && toks[k + 1].raw == "("
        {
            let mut depth = 1usize;
            let mut close = None;
            for (m, t) in toks.iter().enumerate().skip(k + 2) {
                if t.is_other {
                    if t.raw == "(" {
                        depth += 1;
                    } else if t.raw == ")" {
                        depth -= 1;
                        if depth == 0 {
                            close = Some(m);
                            break;
                        }
                    }
                }
            }
            if let Some(end_idx) = close {
                let val = cics_arg_value(&toks[k + 2..end_idx]);
                if !val.is_empty() {
                    match toks[k].up.as_str() {
                        "FILE" | "DATASET" => {
                            let dir = match verb_up {
                                "READ" | "READNEXT" | "READPREV" | "STARTBR" | "ENDBR"
                                | "RESETBR" => Direction::Input,
                                "WRITE" | "REWRITE" | "DELETE" | "UNLOCK" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(IoCategory::Files, &val, dir, &detail, path, line_no);
                        }
                        "MAP" => {
                            let dir = match verb_up {
                                "RECEIVE" => Direction::Input,
                                "SEND" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:map:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        "QUEUE" => {
                            let dir = match verb_up {
                                "READQ" => Direction::Input,
                                "WRITEQ" | "DELETEQ" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:queue:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        "TRANSID" => {
                            let dir = match verb_up {
                                "START" | "RETURN" => Direction::Output,
                                _ => Direction::Both,
                            };
                            collector.add(
                                IoCategory::Routes,
                                &format!("cics:transid:{val}"),
                                dir,
                                &detail,
                                path,
                                line_no,
                            );
                        }
                        _ => {}
                    }
                }
                k = end_idx + 1;
                continue;
            }
        }
        k += 1;
    }
}

#[derive(PartialEq, Eq)]
enum CobolSqlTok {
    Ident(String),
    Host,
    Comma,
    Paren(char),
}

fn clean_cobol_sql_table(tok: &CobolSqlTok) -> Option<String> {
    let CobolSqlTok::Ident(raw) = tok else {
        return None;
    };
    let ident = clean_sql_ident(raw)?.to_ascii_uppercase();
    if matches!(
        ident.as_str(),
        "OF" | "CURRENT"
            | "CURSOR"
            | "FOR"
            | "HOLD"
            | "WITH"
            | "SENSITIVE"
            | "INSENSITIVE"
            | "SCROLL"
            | "ASC"
            | "DESC"
            | "FROM"
            | "WHERE"
            | "INTO"
            | "ONLY"
            | "FETCH"
            | "FIRST"
            | "NEXT"
            | "ROW"
            | "ROWS"
            | "RETURNING"
            | "USING"
            | "DESCRIPTOR"
            | "WAIT"
            | "NOWAIT"
            | "ISOLATION"
            | "SKIP"
            | "LOCKED"
            | "DEFAULT"
            | "LOCAL"
            | "SESSION"
    ) {
        return None;
    }
    Some(ident)
}

fn scan_cobol_sql_io(
    toks: &[ts::cobol::ExecTok],
    path: &str,
    line_no: usize,
    collector: &mut Collector,
) {
    if toks.first().is_some_and(|t| t.is_word && t.up == "INCLUDE") {
        return;
    }
    let mut sql: Vec<CobolSqlTok> = Vec::new();
    let mut idx = 0;
    while idx < toks.len() {
        let t = &toks[idx];
        if t.is_other && t.raw == ":" {
            if toks.get(idx + 1).is_some_and(|n| n.is_word) {
                sql.push(CobolSqlTok::Host);
                idx += 2;
                continue;
            }
        } else if t.is_word {
            let mut name = t.up.clone();
            while toks
                .get(idx + 1)
                .is_some_and(|d| d.is_other && d.raw == ".")
                && let Some(sub) = toks.get(idx + 2).filter(|s| s.is_word)
            {
                name.push('.');
                name.push_str(&sub.up);
                idx += 2;
            }
            sql.push(CobolSqlTok::Ident(name));
        } else if t.is_other {
            match t.raw.as_str() {
                "," => sql.push(CobolSqlTok::Comma),
                "(" => sql.push(CobolSqlTok::Paren('(')),
                ")" => sql.push(CobolSqlTok::Paren(')')),
                _ => {}
            }
        }
        idx += 1;
    }

    let up_at = |i: usize| -> &str {
        match sql.get(i) {
            Some(CobolSqlTok::Ident(s)) => s.as_str(),
            _ => "",
        }
    };
    let mut i = 0;
    while i < sql.len() {
        match up_at(i) {
            "INSERT" | "MERGE" => {
                let detail = if up_at(i) == "MERGE" {
                    "sql:merge"
                } else {
                    "sql:insert"
                };
                if up_at(i + 1) == "INTO"
                    && let Some(tbl) = sql.get(i + 2).and_then(clean_cobol_sql_table)
                {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        detail,
                        path,
                        line_no,
                    );
                    i += 3;
                    continue;
                }
            }
            "UPDATE" => {
                if up_at(i.saturating_sub(1)) != "ON"
                    && let Some(tbl) = sql.get(i + 1).and_then(clean_cobol_sql_table)
                {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        "sql:update",
                        path,
                        line_no,
                    );
                    i += 2;
                    continue;
                }
            }
            "DELETE" => {
                let next = if up_at(i + 1) == "FROM" { i + 2 } else { i + 1 };
                if let Some(tbl) = sql.get(next).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Output,
                        "sql:delete",
                        path,
                        line_no,
                    );
                    i = next + 1;
                    continue;
                }
            }
            "FROM" => {
                let mut j = i + 1;
                while let Some(tbl) = sql.get(j).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Input,
                        "sql:select",
                        path,
                        line_no,
                    );
                    j += 1;
                    if up_at(j) == "AS" {
                        j += 2;
                    } else if sql.get(j).and_then(clean_cobol_sql_table).is_some() {
                        j += 1;
                    }
                    if sql.get(j) == Some(&CobolSqlTok::Comma) {
                        j += 1;
                    } else {
                        break;
                    }
                }
                i = j.max(i + 1);
                continue;
            }
            "JOIN" => {
                if let Some(tbl) = sql.get(i + 1).and_then(clean_cobol_sql_table) {
                    collector.add(
                        IoCategory::Tables,
                        &tbl,
                        Direction::Input,
                        "sql:select",
                        path,
                        line_no,
                    );
                    i += 2;
                    continue;
                }
            }
            _ => {}
        }
        i += 1;
    }
}
