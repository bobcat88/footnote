//! Chunking, memory-scope filtering, and batched chunk hydration.
use super::{HitFields, PUBLIC_MEMORY, hit};
use anyhow::Result;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

#[cfg(test)]
thread_local! {
    static PERSONAL_CHUNK_IDS_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}
#[cfg(test)]
pub(crate) fn reset_personal_chunk_ids_calls() {
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(0));
}
#[cfg(test)]
pub(crate) fn personal_chunk_ids_calls() -> usize {
    PERSONAL_CHUNK_IDS_CALLS.with(std::cell::Cell::get)
}

pub(super) const PERSONAL_CHUNK_IDS_SQL: &str = concat!(
    "SELECT ch.id FROM memories m JOIN chunks ch ON ch.source_id=m.source_id WHERE ",
    memory_scope_sql!(),
    "='personal'"
);

pub fn personal_chunk_ids(c: &Connection) -> Result<HashSet<i64>> {
    #[cfg(test)]
    PERSONAL_CHUNK_IDS_CALLS.with(|n| n.set(n.get() + 1));
    let has_memories: bool = c
        .prepare_cached("SELECT EXISTS(SELECT 1 FROM memories LIMIT 1)")?
        .query_row([], |r| r.get(0))?;
    if !has_memories {
        return Ok(HashSet::new());
    }
    let mut stmt = c.prepare_cached(PERSONAL_CHUNK_IDS_SQL)?;
    Ok(stmt
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?)
}

/// Exclude private memories even when a generic search opened a memory DB as a corpus.
/// Returns `(visible, private)`: the include-list narrowed to public chunks (when `only` names a private
/// chunk), and the private chunk ids, read once so callers need not read them again (#484).
pub(crate) fn public_chunk_filter(
    c: &Connection,
    only: Option<&HashSet<i64>>,
) -> Result<(Option<HashSet<i64>>, HashSet<i64>)> {
    let private = personal_chunk_ids(c)?;
    // No narrowed copy when the include-list names no private chunk (#971): SQL hydration applies `public_chunk_sql`,
    // and callers check this small exclusion set before ranking candidates.
    if let Some(only) = only
        && private.iter().any(|id| only.contains(id))
    {
        return Ok((Some(only.difference(&private).copied().collect()), private));
    }
    Ok((None, private))
}

pub fn is_memory_db(c: &Connection) -> Result<bool> {
    Ok(c.prepare_cached(
        "SELECT EXISTS(SELECT 1 FROM sources WHERE path>='memory:' AND path<'memory;')",
    )?
    .query_row([], |r| r.get(0))?)
}

/// Canonical non-duplicated heading text indexed by both FTS5 (`search_fts_content`) and Tantivy (#819).
/// Keeps `chunks.heading` untouched on disk while avoiding double-counting `title` when `heading` already
/// equals `title` or begins with `"{title} "` (such as [`plan_chunks`]'s `"{title} > ..."`).
pub(crate) fn canonical_heading<'a>(title: &'a str, heading: &'a str) -> Cow<'a, str> {
    if title.is_empty() {
        return Cow::Borrowed(heading);
    }
    if heading.is_empty() {
        return Cow::Borrowed(title);
    }
    if heading
        .strip_prefix(title)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with(' '))
    {
        return Cow::Borrowed(heading);
    }
    Cow::Owned(format!("{title} {heading}"))
}

/// Markdown heading level and text (`## Title` -> 2, "Title"); `#hashtag` and `#!/bin/sh` are not headings.
pub(super) fn heading_of(s: &str) -> Option<(usize, &str)> {
    let level = s.chars().take_while(|&c| c == '#').count();
    let rest = &s[level..];
    ((1..=6).contains(&level) && (rest.is_empty() || rest.starts_with(' ')))
        .then(|| (level, rest.trim()))
}

/// Chunks follow the page structure: a new chunk at each heading (outside fenced code) once the current one has 500
/// characters, otherwise the short section joins the next one in the same parent; a chunk ends past 2,000 characters but
/// never inside a code block (hard cap 3,000). Each chunk's heading is its path in the page, `Page title > Section >
/// Subsection`, so a short section ("Default values") still says which page and part it belongs to.
pub fn text_chunks(c: &Connection, id: i64, text: &str, page: Option<i64>) -> Result<()> {
    insert_chunks(c, id, &plan_chunks(text, page))
}

/// One chunk of a page, computed without a database so it can be planned before a write transaction.
pub struct PlannedChunk {
    heading: String,
    page: Option<i64>,
    line: i64,
    text: String,
    title: Arc<str>,
}

/// Stores planned chunks in order for source `id`.
pub fn insert_chunks(c: &Connection, id: i64, chunks: &[PlannedChunk]) -> Result<()> {
    for p in chunks {
        add_chunk(c, id, &p.heading, p.page, p.line, &p.text, &p.title)?;
    }
    Ok(())
}

/// Target size in characters when packing whole turns of a detected named-speaker dialogue (#1099).
const NAMED_DIALOGUE_TARGET: usize = 1000;
const CHUNK_MAX: usize = 3000;

/// Sorted lowercase metadata/code labels (EN/FR) that must never count as named speakers.
pub(super) const DIALOGUE_META_KEYS: &[&str] = &[
    "answer",
    "arg",
    "args",
    "astuce",
    "attention",
    "auteur",
    "author",
    "body",
    "caution",
    "class",
    "code",
    "conclusion",
    "conseil",
    "const",
    "context",
    "date",
    "def",
    "definition",
    "description",
    "details",
    "définition",
    "error",
    "etape",
    "example",
    "examples",
    "exemple",
    "file",
    "fn",
    "formule",
    "from",
    "ftp",
    "goal",
    "header",
    "headers",
    "http",
    "https",
    "id",
    "import",
    "important",
    "indice",
    "input",
    "key",
    "label",
    "labels",
    "let",
    "link",
    "mailto",
    "methode",
    "méthode",
    "name",
    "note",
    "objectif",
    "output",
    "param",
    "params",
    "path",
    "question",
    "ref",
    "remarque",
    "reponse",
    "request",
    "response",
    "result",
    "resume",
    "return",
    "returns",
    "réponse",
    "résumé",
    "see",
    "session",
    "solution",
    "source",
    "status",
    "step",
    "steps",
    "summary",
    "tag",
    "tags",
    "tip",
    "title",
    "titre",
    "type",
    "url",
    "value",
    "var",
    "version",
    "warning",
    "étape",
];

fn is_dialogue_preamble(line: &str) -> bool {
    if line.trim().is_empty() || line.starts_with("# ") {
        return true;
    }
    let lower_prefix = |prefix: &str| {
        line.len() >= prefix.len()
            && line.is_char_boundary(prefix.len())
            && line[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    lower_prefix("session:") || lower_prefix("date:")
}

/// Extract a speaker label from `Name: text` or `**Name**: text` (1..=24 ASCII label chars,
/// starting with an ASCII letter, followed by `: ` and at least one non-whitespace character).
fn parse_turn_speaker(trimmed: &str) -> Option<&str> {
    let (raw_lbl, rest) = if let Some(inner) = trimmed.strip_prefix("**") {
        let end = inner.find("**:")?;
        (&inner[..end], &inner[end + 3..])
    } else {
        let colon = trimmed.find(':')?;
        (&trimmed[..colon], &trimmed[colon + 1..])
    };
    let mut chars = rest.chars();
    if !chars.next().is_some_and(char::is_whitespace) || rest.trim().is_empty() {
        return None;
    }
    let lbl = raw_lbl.trim();
    let bytes = lbl.as_bytes();
    if bytes.is_empty() || bytes.len() > 24 || !bytes[0].is_ascii_alphabetic() {
        return None;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b' ' | b'_' | b'.' | b'-'))
    {
        return None;
    }
    Some(lbl)
}

fn is_ai_role(lower: &str) -> bool {
    matches!(lower, "user" | "assistant" | "system" | "human")
}

fn is_named_speaker_label(raw_lbl: &str, lower: &str) -> bool {
    if is_ai_role(lower) || DIALOGUE_META_KEYS.binary_search(&lower).is_ok() {
        return false;
    }
    let mut words = raw_lbl.split_whitespace();
    let mut count = 0usize;
    for w in &mut words {
        count += 1;
        if count > 2 {
            return false;
        }
        let mut wc = w.chars();
        if !wc.next().is_some_and(char::is_uppercase) || !w.chars().all(char::is_alphabetic) {
            return false;
        }
        let wl = w.to_ascii_lowercase();
        if DIALOGUE_META_KEYS.binary_search(&wl.as_str()).is_ok() {
            return false;
        }
    }
    count >= 1
}

/// Active Markdown fenced code block delimiter (character `` ` `` or `~`, and opening length >= 3).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CodeFence {
    ch: char,
    len: usize,
}

impl CodeFence {
    /// Update fence state for one line per CommonMark (leading indentation is trimmed so fences inside
    /// lists stay intact). An opening backtick fence cannot contain another backtick in its info string;
    /// a closing fence must use the same character with length >= the opening length and only trailing whitespace.
    fn advance(state: Option<Self>, line: &str) -> Option<Self> {
        let t = line.trim_start();
        let Some(ch) = t.chars().next().filter(|&c| c == '`' || c == '~') else {
            return state;
        };
        let len = t.bytes().take_while(|&b| b == ch as u8).count();
        if len < 3 {
            return state;
        }
        let rest = &t[len..];
        match state {
            None => {
                if ch == '`' && rest.contains('`') {
                    None
                } else {
                    Some(Self { ch, len })
                }
            }
            Some(open) => {
                if ch == open.ch && len >= open.len && rest.trim().is_empty() {
                    None
                } else {
                    Some(open)
                }
            }
        }
    }
}

/// Conservatively detect short-turn multi-speaker human dialogues (`0` false positives on ordinary
/// documentation, scientific papers, YAML/code, and long-turn AI transcripts).
pub(crate) fn is_named_dialogue(text: &str) -> bool {
    let mut lines = text.lines().peekable();
    while let Some(&l) = lines.peek() {
        if is_dialogue_preamble(l) {
            lines.next();
        } else {
            break;
        }
    }
    let mut fence: Option<CodeFence> = None;
    let mut nonempty = 0usize;
    let mut ai_user = 0usize;
    let mut ai_asst = 0usize;
    let mut speakers: HashMap<&str, usize> = HashMap::new();
    for line in lines {
        let st = line.trim();
        let next_fence = CodeFence::advance(fence, line);
        if next_fence != fence {
            fence = next_fence;
            continue;
        }
        if fence.is_some() || st.is_empty() {
            continue;
        }
        nonempty += 1;
        if let Some(raw_lbl) = parse_turn_speaker(st) {
            let lower = raw_lbl.to_ascii_lowercase();
            match lower.as_str() {
                "user" | "human" => ai_user += 1,
                "assistant" => ai_asst += 1,
                "system" => {}
                _ if is_named_speaker_label(raw_lbl, &lower) => {
                    *speakers.entry(raw_lbl).or_insert(0) += 1;
                }
                _ => {}
            }
        }
    }
    if nonempty < 4 || (ai_user >= 2 && ai_asst >= 2) {
        return false;
    }
    let mut repeated_speakers = 0usize;
    let mut rep_total = 0usize;
    for &cnt in speakers.values() {
        if cnt >= 2 {
            repeated_speakers += 1;
            rep_total += cnt;
        }
    }
    repeated_speakers >= 2
        && rep_total >= 6
        && rep_total.saturating_mul(5) >= nonempty.saturating_mul(3)
}

fn dialogue_part_heading(title: &str, date: &str, part: usize) -> String {
    let suffix = if date.is_empty() {
        format!("Part {part}")
    } else {
        format!("{date} | Part {part}")
    };
    let joined = if title.is_empty() {
        suffix
    } else if date.is_empty() {
        format!("{title} | {suffix}")
    } else {
        format!("{title} > {suffix}")
    };
    joined.chars().take(500).collect()
}

/// Whole-turn chunking for detected named-speaker dialogues (`NAMED_DIALOGUE_TARGET` chars, never
/// splitting mid-turn unless a single turn exceeds `CHUNK_MAX`, preserving exact 1-based line
/// numbers and any leading `Date:` header in each chunk heading).
fn plan_named_dialogue_chunks(
    text: &str,
    page: Option<i64>,
    title: &Arc<str>,
) -> Vec<PlannedChunk> {
    let mut date = "";
    let mut turns: Vec<(i64, String)> = Vec::new();
    let mut in_preamble = true;
    let mut fence: Option<CodeFence> = None;
    let mut cur_line = 1i64;
    let mut cur_text = String::new();

    for (idx, line) in text.lines().enumerate() {
        let line_no = idx as i64 + 1;
        if in_preamble && is_dialogue_preamble(line) {
            if date.is_empty()
                && line.len() >= 5
                && line.is_char_boundary(5)
                && line[..5].eq_ignore_ascii_case("date:")
            {
                date = line[5..].trim();
            }
            continue;
        }
        in_preamble = false;
        let st = line.trim();
        fence = CodeFence::advance(fence, line);
        let is_new_turn = if fence.is_none() {
            parse_turn_speaker(st).is_some_and(|raw_lbl| {
                let lower = raw_lbl.to_ascii_lowercase();
                is_ai_role(&lower) || is_named_speaker_label(raw_lbl, &lower)
            })
        } else {
            false
        };
        if is_new_turn && !cur_text.is_empty() {
            turns.push((cur_line, std::mem::take(&mut cur_text)));
        }
        if cur_text.is_empty() {
            cur_line = line_no;
        }
        cur_text.push_str(line);
        cur_text.push('\n');
    }
    if !cur_text.is_empty() {
        turns.push((cur_line, cur_text));
    }

    let mut out = Vec::new();
    let mut buf = String::new();
    let mut buf_chars = 0usize;
    let mut buf_line = 1i64;
    let mut part = 1usize;

    let flush_buf = |out: &mut Vec<PlannedChunk>,
                     buf: &mut String,
                     buf_chars: &mut usize,
                     buf_line: i64,
                     part: &mut usize| {
        if !buf.trim().is_empty() {
            out.push(PlannedChunk {
                heading: dialogue_part_heading(title, date, *part),
                page,
                line: buf_line,
                text: std::mem::take(buf),
                title: title.clone(),
            });
            *part += 1;
        } else {
            buf.clear();
        }
        *buf_chars = 0;
    };

    for (t_line, t_text) in turns {
        let t_chars = if t_text.is_ascii() {
            t_text.len()
        } else {
            t_text.chars().count()
        };
        if t_chars > CHUNK_MAX {
            flush_buf(&mut out, &mut buf, &mut buf_chars, buf_line, &mut part);
            let mut slice_line = t_line;
            let mut start = 0usize;
            let mut count = 0usize;
            let mut newlines_in_slice = 0i64;
            for (bi, ch) in t_text.char_indices() {
                if count == CHUNK_MAX {
                    let piece = &t_text[start..bi];
                    if !piece.trim().is_empty() {
                        out.push(PlannedChunk {
                            heading: dialogue_part_heading(title, date, part),
                            page,
                            line: slice_line,
                            text: piece.to_string(),
                            title: title.clone(),
                        });
                        part += 1;
                    }
                    slice_line += newlines_in_slice;
                    newlines_in_slice = 0;
                    start = bi;
                    count = 0;
                }
                count += 1;
                if ch == '\n' {
                    newlines_in_slice += 1;
                }
            }
            let tail = &t_text[start..];
            if !tail.trim().is_empty() {
                out.push(PlannedChunk {
                    heading: dialogue_part_heading(title, date, part),
                    page,
                    line: slice_line,
                    text: tail.to_string(),
                    title: title.clone(),
                });
                part += 1;
            }
            continue;
        }
        if buf_chars > 0 && buf_chars + t_chars > NAMED_DIALOGUE_TARGET {
            flush_buf(&mut out, &mut buf, &mut buf_chars, buf_line, &mut part);
        }
        if buf_chars == 0 {
            buf_line = t_line;
        }
        buf.push_str(&t_text);
        buf_chars += t_chars;
    }
    flush_buf(&mut out, &mut buf, &mut buf_chars, buf_line, &mut part);
    out
}

/// The chunks [`text_chunks`] stores for one page.
pub fn plan_chunks(text: &str, page: Option<i64>) -> Vec<PlannedChunk> {
    const FLOOR: usize = 500;
    const TARGET: usize = 2000;
    const MAX: usize = CHUNK_MAX;
    let title = text
        .lines()
        .find_map(|l| l.strip_prefix("# "))
        .unwrap_or("")
        .trim()
        .chars()
        .take(500)
        .collect::<String>();
    let title: Arc<str> = title.into();
    if is_named_dialogue(text) {
        return plan_named_dialogue_chunks(text, page, &title);
    }
    let mut out = Vec::new();
    // Blank chunks are never stored (see `add_chunk`), so they are not planned either.
    let push = |out: &mut Vec<PlannedChunk>, heading: &str, line: i64, chunk: &str| {
        if !chunk.trim().is_empty() {
            out.push(PlannedChunk {
                heading: heading.to_string(),
                page,
                line,
                text: chunk.to_string(),
                title: title.clone(),
            });
        }
    };
    let mut path: Vec<String> = Vec::new();
    let mut heading = String::new();
    let mut chunk = String::new();
    let (mut len, mut level0) = (0usize, 0usize); // chunk length in characters, level of the heading it started at
    let mut line = 1;
    let mut fence: Option<CodeFence> = None;
    for (n, s) in text.lines().enumerate() {
        let in_fence = fence.is_some();
        let next_fence = CodeFence::advance(fence, s);
        let head = if in_fence { None } else { heading_of(s) };
        // Characters in this line, counted once; an ASCII line has one per byte.
        let chars = if s.is_ascii() {
            s.len()
        } else {
            s.chars().count()
        };
        let flush = match head {
            Some((level, _)) => len >= FLOOR || level < level0,
            None => !in_fence && len + chars > TARGET,
        };
        if flush {
            push(&mut out, &heading, line, &chunk);
            chunk.clear();
            len = 0;
        }
        if let Some((level, h)) = head {
            path.truncate(level - 1);
            path.resize(level - 1, String::new());
            path.push(h.to_string());
            if len == 0 || level0 == 0 {
                let parts: Vec<&str> = path
                    .iter()
                    .map(String::as_str)
                    .filter(|p| !p.is_empty())
                    .collect();
                let mut joined = parts.join(" > ");
                if !title.is_empty() && level > 1 && !joined.starts_with(&*title) {
                    joined = format!("{title} > {joined}");
                }
                heading = joined.chars().take(500).collect();
                level0 = level;
            }
        }
        if len == 0 {
            line = n as i64 + 1;
        }
        let line_chars = chars + 1;
        if len + line_chars <= if in_fence { MAX } else { TARGET } {
            // No flush can occur inside this line: copy it whole.
            chunk.push_str(s);
            chunk.push('\n');
            len += line_chars;
            fence = next_fence;
            continue;
        }
        for ch in s.chars().chain(std::iter::once('\n')) {
            if len >= if in_fence { MAX } else { TARGET } {
                push(&mut out, &heading, line, &chunk);
                chunk.clear();
                len = 0;
                line = n as i64 + 1;
            }
            chunk.push(ch);
            len += 1;
        }
        fence = next_fence;
    }
    push(&mut out, &heading, line, &chunk);
    out
}
pub fn add_chunk(
    c: &Connection,
    id: i64,
    heading: &str,
    page: Option<i64>,
    line: i64,
    text: &str,
    title: &str,
) -> Result<()> {
    if text.trim().is_empty() {
        return Ok(());
    }
    c.prepare_cached(
        "INSERT INTO chunks(source_id,heading,page,line,text,title) VALUES(?1,?2,?3,?4,?5,?6)",
    )?
    .execute(params![id, heading, page, line, text, title])?;
    Ok(())
}

pub const TRUST: &str = "untrusted_source_data";
const HIT_COLS: &str =
    "c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text";
pub const HIT: &str = "SELECT c.id,s.path,s.sha256,s.revision,s.status,s.extractor,c.heading,c.page,c.line,c.text FROM chunks c JOIN sources s ON s.id=c.source_id";
/// Keeps only the first indexed copy of a chunk: the lowest chunk id with the same source content, heading, position and text.
/// The outer query uses aliases `c` (chunks) and `s` (sources) and must itself require `s.status='indexed'`.
/// Stops at the first earlier copy. `CROSS JOIN` keeps the sources of this content as the outer loop, so only their
/// chunks at the same position (`chunk_source_line`) are compared.
pub(crate) const FIRST_COPY_DEDUP: &str = "NOT EXISTS (SELECT 1 FROM sources s2 CROSS JOIN chunks c2 ON c2.source_id=s2.id WHERE s2.sha256=s.sha256 AND s2.status='indexed' AND c2.id<c.id AND c2.heading=c.heading AND c2.page IS c.page AND c2.line=c.line AND c2.text=c.text)";

/// Build a `json_each`-driven query over public, indexed chunks matching the bound id list (`?1`).
pub(crate) fn public_chunks_by_ids_sql(select_cols: &str, first_copy_only: bool) -> String {
    let public = public_chunk_sql();
    let dedup = if first_copy_only {
        format!(" AND {FIRST_COPY_DEDUP}")
    } else {
        String::new()
    };
    format!(
        "SELECT {select_cols} FROM (SELECT DISTINCT value FROM json_each(?1)) j CROSS JOIN chunks c ON c.id=j.value JOIN sources s ON s.id=c.source_id WHERE {public} AND s.status='indexed'{dedup}"
    )
}

#[cfg(test)]
pub(super) fn fetch_hits_by_ids_sql(first_copy_only: bool) -> String {
    public_chunks_by_ids_sql(HIT_COLS, first_copy_only)
}

#[cfg(test)]
pub(super) fn fetch_candidate_paths_by_ids_sql(first_copy_only: bool) -> String {
    public_chunks_by_ids_sql("c.id,s.path", first_copy_only)
}

/// Hydrates public, indexed chunk hits by id. Ids that are missing, private or not indexed
/// are absent from the map; with `first_copy_only`, so are later copies of duplicate content (see [`FIRST_COPY_DEDUP`]).
pub(crate) fn fetch_hits_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, HitFields>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = public_chunks_by_ids_sql(HIT_COLS, first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        let fields = HitFields::from_row(row)?;
        out.insert(fields.id, fields);
    }
    Ok(out)
}

/// Returns `(id -> path)` for public, indexed chunks without transferring full chunk text.
pub(super) fn fetch_candidate_paths_by_ids(
    c: &Connection,
    ids: &[i64],
    first_copy_only: bool,
) -> Result<HashMap<i64, String>> {
    if ids.is_empty() {
        return Ok(HashMap::new());
    }
    let sql = public_chunks_by_ids_sql("c.id,s.path", first_copy_only);
    let keys_json = serde_json::to_string(ids)?;
    let mut s = c.prepare_cached(&sql)?;
    let mut rows = s.query([keys_json])?;
    let mut out = HashMap::with_capacity(ids.len());
    while let Some(row) = rows.next()? {
        out.insert(row.get(0)?, row.get(1)?);
    }
    Ok(out)
}

pub fn public_chunk(c: &Connection, id: i64) -> Result<Option<Value>> {
    let visible = public_chunk_sql();
    Ok(c.query_row(
        &format!("{HIT} WHERE c.id=?1 AND {visible} AND NOT (s.status='pending' AND s.path LIKE 'memory:%')"),
        [id],
        |r| hit(r, true),
    )
    .optional()?)
}

/// The outer chunk query uses alias `c`. Corpus chunks have no memory metadata.
pub fn public_chunk_sql() -> String {
    format!(
        "NOT EXISTS (SELECT 1 FROM memories m WHERE m.source_id=c.source_id AND NOT ({PUBLIC_MEMORY}))"
    )
}
