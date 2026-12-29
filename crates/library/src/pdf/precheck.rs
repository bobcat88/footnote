//! Pure-Rust precheck of a PDF's Form XObject graph, run before any byte reaches C++ PDFium. No PDFium dependency.

use super::MAX_PAGE_OBJECT_VISITS;
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
};

pub(super) const MAX_PRECHECK_INFLATE_BYTES: u64 = 16 * 1024 * 1024;
pub(super) const MAX_PRECHECK_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILTER_CHAIN_LEN: usize = 4;
const MAX_OBJSTM_OBJECTS: usize = 100_000;
const MAX_CONTENT_OWNER_PAIRS: usize = 250_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PrecheckOutcome {
    Safe,
    Undecided,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum StreamDecode {
    Decoded(Vec<u8>),
    Undecided,
}

fn is_pdf_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\r' | b'\n' | b'\x0c' | 0)
}

fn is_pdf_delim(b: u8) -> bool {
    matches!(
        b,
        b'(' | b')' | b'<' | b'>' | b'[' | b']' | b'{' | b'}' | b'/' | b'%'
    )
}

fn is_pdf_boundary(bytes: &[u8], idx: usize) -> bool {
    match bytes.get(idx).copied() {
        None => true,
        Some(b) => is_pdf_ws(b) || is_pdf_delim(b),
    }
}

fn skip_pdf_ws(bytes: &[u8], mut idx: usize) -> usize {
    while let Some(b) = bytes.get(idx).copied() {
        if is_pdf_ws(b) {
            idx = idx.saturating_add(1);
        } else if b == b'%' {
            idx = skip_pdf_comment(bytes, idx);
        } else {
            break;
        }
    }
    idx
}

fn find_subslice(haystack: &[u8], needle: &[u8], start: usize) -> Option<usize> {
    if needle.is_empty() {
        return Some(start);
    }
    let slice = haystack.get(start..)?;
    slice
        .windows(needle.len())
        .position(|w| w == needle)
        .and_then(|pos| start.checked_add(pos))
}

fn parse_u32_token(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let mut idx = start;
    let mut value: u32 = 0;
    let mut seen = false;
    while let Some(b) = bytes.get(idx).copied() {
        if !b.is_ascii_digit() {
            break;
        }
        let digit = u32::from(b.checked_sub(b'0')?);
        value = value.checked_mul(10)?.checked_add(digit)?;
        idx = idx.saturating_add(1);
        seen = true;
    }
    seen.then_some((value, idx))
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => b.checked_sub(b'0'),
        b'a'..=b'f' => b.checked_sub(b'a').and_then(|v| v.checked_add(10)),
        b'A'..=b'F' => b.checked_sub(b'A').and_then(|v| v.checked_add(10)),
        _ => None,
    }
}

fn unescape_pdf_name(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0usize;
    while let Some(b) = raw.get(i).copied() {
        if b == b'#'
            && let Some(hi) = raw.get(i.saturating_add(1)).copied().and_then(hex_nibble)
            && let Some(lo) = raw.get(i.saturating_add(2)).copied().and_then(hex_nibble)
        {
            out.push((hi << 4) | lo);
            i = i.saturating_add(3);
            continue;
        }
        out.push(b);
        i = i.saturating_add(1);
    }
    out
}

fn parse_pdf_name(bytes: &[u8], start: usize) -> Option<(Vec<u8>, usize)> {
    if bytes.get(start).copied() != Some(b'/') {
        return None;
    }
    let mut idx = start.saturating_add(1);
    let name_start = idx;
    while let Some(b) = bytes.get(idx).copied() {
        if is_pdf_ws(b) || is_pdf_delim(b) {
            break;
        }
        idx = idx.saturating_add(1);
    }
    let slice = bytes.get(name_start..idx)?;
    if slice.is_empty() {
        return None;
    }
    Some((unescape_pdf_name(slice), idx))
}

fn parse_indirect_ref(bytes: &[u8], start: usize) -> Option<(u32, usize)> {
    let idx = skip_pdf_ws(bytes, start);
    let (obj_num, after_obj) = parse_u32_token(bytes, idx)?;
    if !is_pdf_boundary(bytes, after_obj) {
        return None;
    }
    let gen_start = skip_pdf_ws(bytes, after_obj);
    let (_gen_num, after_gen) = parse_u32_token(bytes, gen_start)?;
    if !is_pdf_boundary(bytes, after_gen) {
        return None;
    }
    let r_pos = skip_pdf_ws(bytes, after_gen);
    if bytes.get(r_pos).copied() != Some(b'R') {
        return None;
    }
    let end = r_pos.saturating_add(1);
    is_pdf_boundary(bytes, end).then_some((obj_num, end))
}

fn extract_matching_dict_slice(bytes: &[u8], start: usize) -> Option<(&[u8], usize)> {
    let end = find_top_level_dict_end(bytes, start)?;
    let inner = bytes.get(start.checked_add(2)?..end.checked_sub(2)?)?;
    Some((inner, end))
}

fn parse_dict_name_refs(bytes: &[u8]) -> Vec<(Vec<u8>, u32)> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        match bytes.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(bytes, idx);
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(bytes, idx);
            }
            Some(b'<') => {
                if bytes.get(idx..idx.saturating_add(2)) == Some(b"<<") {
                    idx = idx.saturating_add(2);
                } else {
                    match skip_pdf_hex_string(bytes, idx) {
                        Some(next) => idx = next,
                        None => break,
                    }
                }
            }
            Some(b'/') => {
                if let Some((name, after_name)) = parse_pdf_name(bytes, idx) {
                    let val_start = skip_pdf_ws(bytes, after_name);
                    if let Some((target, after_ref)) = parse_indirect_ref(bytes, val_start) {
                        out.push((name, target));
                        idx = after_ref;
                        continue;
                    }
                    idx = val_start;
                } else {
                    idx = idx.saturating_add(1);
                }
            }
            _ => {
                idx = idx.saturating_add(1);
            }
        }
    }
    out
}

pub(super) fn parse_xobject_entries(header: &[u8]) -> (Vec<(Vec<u8>, u32)>, Vec<u32>) {
    let mut inline = Vec::new();
    let mut indirect = Vec::new();
    let mut dict_matches: Option<HashMap<usize, usize>> = None;
    let mut idx = 0usize;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
                continue;
            }
            Some(b'<') => {
                if header.get(idx..idx.saturating_add(2)) == Some(b"<<") {
                    idx = idx.saturating_add(2);
                    continue;
                }
                match skip_pdf_hex_string(header, idx) {
                    Some(next) => {
                        idx = next;
                        continue;
                    }
                    None => break,
                }
            }
            Some(b'/') => {}
            _ => {
                idx = idx.saturating_add(1);
                continue;
            }
        }
        let Some((name, after_key)) = parse_pdf_name(header, idx) else {
            idx = idx.saturating_add(1);
            continue;
        };
        if name != b"XObject" {
            idx = after_key;
            continue;
        }
        let val_start = skip_pdf_ws(header, after_key);
        let is_dict_open = val_start
            .checked_add(2)
            .and_then(|end| header.get(val_start..end))
            == Some(b"<<");
        if is_dict_open {
            let matched = if let Some(table) = dict_matches.as_ref() {
                table.get(&val_start).copied().and_then(|end| {
                    let inner = header.get(val_start.saturating_add(2)..end.checked_sub(2)?)?;
                    Some((inner, end))
                })
            } else if let Some(found) = extract_matching_dict_slice(header, val_start) {
                Some(found)
            } else {
                // First unclosed `<<`: precompute all remaining `<<`/`>>` matches in one
                // linear pass so repeated unclosed `/XObject <<` cannot go quadratic (#880).
                dict_matches = Some(build_pdf_dict_match_table(header, val_start));
                None
            };
            if let Some((dict_slice, after_dict)) = matched {
                inline.extend(parse_dict_name_refs(dict_slice));
                idx = after_dict;
            } else {
                idx = val_start.saturating_add(2);
            }
        } else if let Some((ref_obj, after_ref)) = parse_indirect_ref(header, val_start) {
            indirect.push(ref_obj);
            idx = after_ref;
        } else {
            idx = val_start;
        }
    }
    (inline, indirect)
}

fn parse_resources_refs(header: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
            }
            Some(b'<') => {
                if header.get(idx..idx.saturating_add(2)) == Some(b"<<") {
                    idx = idx.saturating_add(2);
                } else {
                    match skip_pdf_hex_string(header, idx) {
                        Some(next) => idx = next,
                        None => break,
                    }
                }
            }
            Some(b'/') => {
                if let Some((name, after_name)) = parse_pdf_name(header, idx) {
                    if name == b"Resources" {
                        let val_start = skip_pdf_ws(header, after_name);
                        if let Some((ref_obj, after_ref)) = parse_indirect_ref(header, val_start) {
                            out.push(ref_obj);
                            idx = after_ref;
                            continue;
                        }
                        idx = val_start;
                        continue;
                    }
                    idx = after_name;
                } else {
                    idx = idx.saturating_add(1);
                }
            }
            _ => {
                idx = idx.saturating_add(1);
            }
        }
    }
    out
}

fn find_closing_bracket(bytes: &[u8], start: usize) -> Option<usize> {
    let mut idx = start;
    while let Some(b) = bytes.get(idx).copied() {
        match b {
            b'%' => idx = skip_pdf_comment(bytes, idx),
            b']' => return Some(idx),
            _ => idx = idx.saturating_add(1),
        }
    }
    None
}

fn parse_indirect_ref_array_slice(bytes: &[u8], start: usize, close: usize) -> Vec<u32> {
    let mut out = Vec::new();
    let mut cur = start;
    while cur < close {
        cur = skip_pdf_ws(bytes, cur);
        if cur >= close {
            break;
        }
        if let Some((obj_num, next)) = parse_indirect_ref(bytes, cur) {
            out.push(obj_num);
            cur = next;
        } else if bytes.get(cur).copied().is_some_and(|b| b.is_ascii_digit()) {
            while cur < close && bytes.get(cur).copied().is_some_and(|b| b.is_ascii_digit()) {
                cur = cur.saturating_add(1);
            }
        } else {
            cur = cur.saturating_add(1);
        }
    }
    out
}

fn parse_indirect_ref_array_body(bytes: &[u8]) -> Vec<u32> {
    let start = skip_pdf_ws(bytes, 0);
    if bytes.get(start).copied() != Some(b'[') {
        return Vec::new();
    }
    let Some(close) = find_closing_bracket(bytes, start.saturating_add(1)) else {
        return Vec::new();
    };
    parse_indirect_ref_array_slice(bytes, start.saturating_add(1), close)
}

fn parse_contents_refs(header: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let mut no_closing_bracket = false;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
                continue;
            }
            Some(b'<') => {
                if header.get(idx..idx.saturating_add(2)) == Some(b"<<") {
                    idx = idx.saturating_add(2);
                    continue;
                }
                match skip_pdf_hex_string(header, idx) {
                    Some(next) => {
                        idx = next;
                        continue;
                    }
                    None => break,
                }
            }
            Some(b'/') => {}
            _ => {
                idx = idx.saturating_add(1);
                continue;
            }
        }
        let Some((name, after_key)) = parse_pdf_name(header, idx) else {
            idx = idx.saturating_add(1);
            continue;
        };
        if name != b"Contents" {
            idx = after_key;
            continue;
        }
        let val_start = skip_pdf_ws(header, after_key);
        if header.get(val_start).copied() == Some(b'[') {
            if !no_closing_bracket {
                if let Some(close) = find_closing_bracket(header, val_start.saturating_add(1)) {
                    out.extend(parse_indirect_ref_array_slice(
                        header,
                        val_start.saturating_add(1),
                        close,
                    ));
                    idx = close.saturating_add(1);
                    continue;
                }
                no_closing_bracket = true;
            }
            idx = val_start.saturating_add(1);
            continue;
        } else if let Some((obj_num, next)) = parse_indirect_ref(header, val_start) {
            out.push(obj_num);
            idx = next;
            continue;
        }
        idx = val_start;
    }
    out
}

enum StreamKeywordMatch {
    Found(usize, usize),
    Ambiguous,
    None,
}

fn find_stream_keyword(body: &[u8], start: usize) -> StreamKeywordMatch {
    let key = b"stream";
    let mut idx = start;
    while let Some(pos) = find_subslice(body, key, idx) {
        let prev_ok = pos
            .checked_sub(1)
            .is_none_or(|prev| is_pdf_boundary(body, prev));
        let after = pos.saturating_add(key.len());
        if prev_ok {
            let next_two = after.checked_add(2);
            if next_two.and_then(|end| body.get(after..end)) == Some(b"\r\n") {
                return StreamKeywordMatch::Found(pos, after.saturating_add(2));
            }
            match body.get(after).copied() {
                Some(b'\n' | b'\r') => {
                    return StreamKeywordMatch::Found(pos, after.saturating_add(1));
                }
                Some(b' ' | b'\t' | b'\x0c' | b'\0') => {
                    return StreamKeywordMatch::Ambiguous;
                }
                _ => {}
            }
        }
        idx = after;
    }
    StreamKeywordMatch::None
}

fn find_top_level_dict_end(bytes: &[u8], start: usize) -> Option<usize> {
    let opener = start.checked_add(2)?;
    if bytes.get(start..opener) != Some(b"<<") {
        return None;
    }
    let mut idx = opener;
    let mut depth: usize = 1;
    while idx < bytes.len() {
        match bytes.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(bytes, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(bytes, idx);
                continue;
            }
            _ => {}
        }
        let pair = idx.checked_add(2).and_then(|end| bytes.get(idx..end));
        if pair == Some(b"<<") {
            depth = depth.saturating_add(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            depth = depth.checked_sub(1)?;
            idx = idx.saturating_add(2);
            if depth == 0 {
                return Some(idx);
            }
            continue;
        }
        if bytes.get(idx).copied() == Some(b'<') {
            idx = skip_pdf_hex_string(bytes, idx)?;
            continue;
        }
        idx = idx.saturating_add(1);
    }
    None
}

enum StreamExtract<'a> {
    Found(&'a [u8], &'a [u8]),
    Ambiguous,
    None,
}

fn extract_stream_payload(obj_body: &[u8]) -> StreamExtract<'_> {
    let start = skip_pdf_ws(obj_body, 0);
    let search_from = if obj_body.get(start..start.saturating_add(2)) == Some(b"<<") {
        let Some(dict_end) = find_top_level_dict_end(obj_body, start) else {
            return StreamExtract::None;
        };
        skip_pdf_ws(obj_body, dict_end)
    } else {
        0
    };
    let (kw_pos, payload_start) = match find_stream_keyword(obj_body, search_from) {
        StreamKeywordMatch::Found(pos, p_start) => (pos, p_start),
        StreamKeywordMatch::Ambiguous => return StreamExtract::Ambiguous,
        StreamKeywordMatch::None => return StreamExtract::None,
    };
    let Some(end_pos) = find_subslice(obj_body, b"endstream", payload_start) else {
        return StreamExtract::None;
    };
    let mut payload_end = end_pos;
    if payload_end > payload_start
        && let Some(prev) = payload_end.checked_sub(1)
        && obj_body.get(prev).copied() == Some(b'\n')
    {
        payload_end = prev;
    }
    if payload_end > payload_start
        && let Some(prev) = payload_end.checked_sub(1)
        && obj_body.get(prev).copied() == Some(b'\r')
    {
        payload_end = prev;
    }
    let (Some(header), Some(payload)) = (
        obj_body.get(..kw_pos),
        obj_body.get(payload_start..payload_end),
    ) else {
        return StreamExtract::None;
    };
    StreamExtract::Found(header, payload)
}

fn build_pdf_dict_match_table(bytes: &[u8], start: usize) -> HashMap<usize, usize> {
    let mut stack: Vec<usize> = Vec::new();
    let mut matches: HashMap<usize, usize> = HashMap::new();
    let mut idx = start;
    while idx < bytes.len() {
        match bytes.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(bytes, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(bytes, idx);
                continue;
            }
            _ => {}
        }
        let pair = idx.checked_add(2).and_then(|end| bytes.get(idx..end));
        if pair == Some(b"<<") {
            stack.push(idx);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            if let Some(open_pos) = stack.pop() {
                matches.insert(open_pos, idx.saturating_add(2));
            }
            idx = idx.saturating_add(2);
            continue;
        }
        if bytes.get(idx).copied() == Some(b'<') {
            match skip_pdf_hex_string(bytes, idx) {
                Some(next) => {
                    idx = next;
                    continue;
                }
                None => break,
            }
        }
        idx = idx.saturating_add(1);
    }
    matches
}

#[cfg(test)]
pub(super) fn scan_indirect_objects(bytes: &[u8]) -> Vec<(u32, &[u8])> {
    scan_indirect_objects_checked(bytes).0
}

fn scan_indirect_objects_checked(bytes: &[u8]) -> (Vec<(u32, &[u8])>, bool) {
    let mut out = Vec::new();
    let mut ambiguous = false;
    let mut idx = 0usize;
    let mut dict_matches: Option<HashMap<usize, usize>> = None;
    let mut no_endstream_from: Option<usize> = None;
    let mut last_comment_run: Option<(usize, usize)> = None;
    let obj_kw = b"obj";
    while let Some(kw_pos) = find_subslice(bytes, obj_kw, idx) {
        let after_kw = kw_pos.saturating_add(obj_kw.len());
        let prev_ok = kw_pos
            .checked_sub(1)
            .is_none_or(|prev| is_pdf_ws(bytes.get(prev).copied().unwrap_or(b' ')));
        if !prev_ok || !is_pdf_boundary(bytes, after_kw) {
            idx = after_kw;
            continue;
        }
        // Walk backward to locate `<obj_num> <gen_num>` immediately before `obj`.
        let mut gen_end = kw_pos;
        while let Some(prev) = gen_end.checked_sub(1)
            && bytes.get(prev).copied().is_some_and(is_pdf_ws)
        {
            gen_end = prev;
        }
        let mut gen_start = gen_end;
        while let Some(prev) = gen_start.checked_sub(1)
            && bytes.get(prev).copied().is_some_and(|b| b.is_ascii_digit())
        {
            gen_start = prev;
        }
        let mut num_end = gen_start;
        while let Some(prev) = num_end.checked_sub(1)
            && bytes.get(prev).copied().is_some_and(is_pdf_ws)
        {
            num_end = prev;
        }
        let mut num_start = num_end;
        while let Some(prev) = num_start.checked_sub(1)
            && bytes.get(prev).copied().is_some_and(|b| b.is_ascii_digit())
        {
            num_start = prev;
        }
        let num_boundary_ok = num_start
            .checked_sub(1)
            .is_none_or(|prev| is_pdf_boundary(bytes, prev));
        let parsed_num = (gen_start < gen_end && num_start < num_end && num_boundary_ok)
            .then(|| parse_u32_token(bytes, num_start))
            .flatten();
        let Some((obj_num, parsed_end)) = parsed_num else {
            idx = after_kw;
            continue;
        };
        if parsed_end != num_end {
            idx = after_kw;
            continue;
        }
        let body_start = skip_pdf_ws_cached(bytes, after_kw, &mut last_comment_run);
        let dict_end = if bytes.get(body_start..body_start.saturating_add(2)) == Some(b"<<") {
            let found = if let Some(table) = dict_matches.as_ref() {
                table.get(&body_start).copied()
            } else if let Some(end) = find_top_level_dict_end(bytes, body_start) {
                Some(end)
            } else {
                dict_matches = Some(build_pdf_dict_match_table(bytes, body_start));
                None
            };
            if found.is_none() {
                ambiguous = true;
            }
            found
        } else {
            None
        };
        let search_from = dict_end.unwrap_or(after_kw);
        let Some(raw_endobj) = find_subslice(bytes, b"endobj", after_kw) else {
            ambiguous = true;
            break;
        };
        let next_endobj = if let Some(de) = dict_end {
            if raw_endobj < de {
                ambiguous = true;
                let Some(after_dict_endobj) = find_subslice(bytes, b"endobj", de) else {
                    ambiguous = true;
                    break;
                };
                after_dict_endobj
            } else {
                raw_endobj
            }
        } else {
            raw_endobj
        };
        let end_obj = if let Some(prefix) = bytes.get(..next_endobj) {
            match find_stream_keyword(prefix, search_from) {
                StreamKeywordMatch::Found(_, s_start)
                    if no_endstream_from.is_none_or(|wm| s_start < wm) =>
                {
                    if let Some(endstream_pos) = find_subslice(bytes, b"endstream", s_start) {
                        let Some(after_stream_endobj) =
                            find_subslice(bytes, b"endobj", endstream_pos.saturating_add(9))
                        else {
                            ambiguous = true;
                            break;
                        };
                        after_stream_endobj
                    } else {
                        no_endstream_from =
                            Some(no_endstream_from.map_or(s_start, |wm| wm.min(s_start)));
                        next_endobj
                    }
                }
                StreamKeywordMatch::Ambiguous => {
                    ambiguous = true;
                    next_endobj
                }
                _ => next_endobj,
            }
        } else {
            next_endobj
        };
        if let Some(body) = bytes.get(after_kw..end_obj) {
            out.push((obj_num, body));
        }
        idx = end_obj.saturating_add(6);
    }
    (out, ambiguous)
}

fn skip_pdf_ws_cached(
    bytes: &[u8],
    mut idx: usize,
    last_comment_run: &mut Option<(usize, usize)>,
) -> usize {
    while let Some(b) = bytes.get(idx).copied() {
        if is_pdf_ws(b) {
            idx = idx.saturating_add(1);
        } else if b == b'%' {
            if let Some(&(run_start, run_end)) = last_comment_run.as_ref()
                && idx >= run_start
                && idx < run_end
            {
                return run_end;
            }
            let run_start = idx;
            let run_end = skip_pdf_ws(bytes, skip_pdf_comment(bytes, idx));
            *last_comment_run = Some((run_start, run_end));
            return run_end;
        } else {
            break;
        }
    }
    idx
}

fn count_do_invocations(stream_bytes: &[u8]) -> HashMap<Vec<u8>, usize> {
    let mut counts: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut idx = 0usize;
    let mut last_comment: Option<(usize, usize)> = None;
    while idx < stream_bytes.len() {
        match stream_bytes.get(idx).copied() {
            Some(b'%') => {
                idx = idx.saturating_add(1);
            }
            Some(b'/') => {
                if let Some((name, after_name)) = parse_pdf_name(stream_bytes, idx) {
                    let op_start = skip_pdf_ws_cached(stream_bytes, after_name, &mut last_comment);
                    let op_end = op_start.checked_add(2);
                    if op_end.and_then(|end| stream_bytes.get(op_start..end)) == Some(b"Do")
                        && op_end.is_some_and(|end| is_pdf_boundary(stream_bytes, end))
                    {
                        let entry = counts.entry(name).or_insert(0);
                        *entry = entry.saturating_add(1);
                    }
                    idx = after_name;
                } else {
                    idx = idx.saturating_add(1);
                }
            }
            _ => {
                idx = idx.saturating_add(1);
            }
        }
    }
    counts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SupportedFilter {
    Flate,
    Ascii85,
    AsciiHex,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum FilterSpec {
    Supported(Vec<SupportedFilter>),
    Undecided,
}

enum DecodeErr {
    LimitExceeded(anyhow::Error),
    Corrupt { err: anyhow::Error, produced: u64 },
}

fn limit_error(is_total_cap: bool) -> anyhow::Error {
    if is_total_cap {
        anyhow::anyhow!(
            "PDF document reached precheck total inflation limit ({MAX_PRECHECK_TOTAL_BYTES} bytes)"
        )
    } else {
        anyhow::anyhow!(
            "PDF stream reached precheck inflation limit ({MAX_PRECHECK_INFLATE_BYTES} bytes)"
        )
    }
}

fn parse_supported_filter_name(name: &[u8]) -> Option<SupportedFilter> {
    match name {
        b"FlateDecode" => Some(SupportedFilter::Flate),
        b"ASCII85Decode" => Some(SupportedFilter::Ascii85),
        b"ASCIIHexDecode" => Some(SupportedFilter::AsciiHex),
        _ => None,
    }
}

fn skip_pdf_literal_string(bytes: &[u8], start: usize) -> usize {
    if bytes.get(start).copied() != Some(b'(') {
        return start;
    }
    let mut idx = start.saturating_add(1);
    let mut depth: usize = 1;
    while let Some(b) = bytes.get(idx).copied() {
        match b {
            b'\\' => {
                idx = idx.saturating_add(2);
            }
            b'(' => {
                depth = depth.saturating_add(1);
                idx = idx.saturating_add(1);
            }
            b')' => {
                depth = depth.saturating_sub(1);
                idx = idx.saturating_add(1);
                if depth == 0 {
                    break;
                }
            }
            _ => {
                idx = idx.saturating_add(1);
            }
        }
    }
    idx
}

fn skip_pdf_comment(bytes: &[u8], start: usize) -> usize {
    if bytes.get(start).copied() != Some(b'%') {
        return start;
    }
    let mut idx = start.saturating_add(1);
    while let Some(b) = bytes.get(idx).copied() {
        idx = idx.saturating_add(1);
        if b == b'\n' || b == b'\r' {
            break;
        }
    }
    idx
}

fn skip_pdf_hex_string(bytes: &[u8], start: usize) -> Option<usize> {
    if bytes.get(start).copied() != Some(b'<') {
        return Some(start);
    }
    let mut idx = start.saturating_add(1);
    while let Some(b) = bytes.get(idx).copied() {
        idx = idx.saturating_add(1);
        if b == b'>' {
            return Some(idx);
        }
    }
    None
}

fn parse_filter_value(header: &[u8], start: usize) -> Result<(FilterSpec, usize)> {
    let val_start = skip_pdf_ws(header, start);
    match header.get(val_start).copied() {
        Some(b'/') => {
            let Some((name, after_name)) = parse_pdf_name(header, val_start) else {
                return Ok((FilterSpec::Undecided, val_start.saturating_add(1)));
            };
            match parse_supported_filter_name(&name) {
                Some(filter) => Ok((FilterSpec::Supported(vec![filter]), after_name)),
                None => Ok((FilterSpec::Undecided, after_name)),
            }
        }
        Some(b'[') => {
            let mut cur = val_start.saturating_add(1);
            let mut filters: Vec<SupportedFilter> = Vec::new();
            let mut filter_count: usize = 0;
            let mut undecided = false;
            loop {
                cur = skip_pdf_ws(header, cur);
                match header.get(cur).copied() {
                    Some(b']') => {
                        cur = cur.saturating_add(1);
                        break;
                    }
                    Some(b'/') => {
                        let Some((name, next)) = parse_pdf_name(header, cur) else {
                            return Ok((FilterSpec::Undecided, cur.saturating_add(1)));
                        };
                        filter_count = filter_count.saturating_add(1);
                        if filter_count > MAX_FILTER_CHAIN_LEN {
                            bail!(
                                "PDF stream filter chain exceeds precheck limit ({MAX_FILTER_CHAIN_LEN})"
                            );
                        }
                        match parse_supported_filter_name(&name) {
                            Some(filter) => filters.push(filter),
                            None => undecided = true,
                        }
                        cur = next;
                    }
                    _ => {
                        return Ok((FilterSpec::Undecided, cur));
                    }
                }
            }
            if undecided {
                Ok((FilterSpec::Undecided, cur))
            } else {
                Ok((FilterSpec::Supported(filters), cur))
            }
        }
        _ => {
            let after = parse_indirect_ref(header, val_start)
                .map(|(_, end)| end)
                .unwrap_or(val_start);
            Ok((FilterSpec::Undecided, after))
        }
    }
}

fn parse_stream_filter(header: &[u8]) -> Result<FilterSpec> {
    let mut idx = skip_pdf_ws(header, 0);
    if idx.checked_add(2).and_then(|end| header.get(idx..end)) == Some(b"<<") {
        idx = idx.saturating_add(2);
    }
    let mut depth: usize = 0;
    let mut found: Option<FilterSpec> = None;
    let mut has_decode_parms = false;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
                continue;
            }
            _ => {}
        }
        let pair = idx.checked_add(2).and_then(|end| header.get(idx..end));
        if pair == Some(b"<<") {
            depth = depth.saturating_add(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            depth = depth.saturating_sub(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if header.get(idx).copied() == Some(b'<') {
            match skip_pdf_hex_string(header, idx) {
                Some(next) => {
                    idx = next;
                    continue;
                }
                None => return Ok(FilterSpec::Undecided),
            }
        }
        if depth == 0
            && header.get(idx).copied() == Some(b'/')
            && let Some((name, after_name)) = parse_pdf_name(header, idx)
        {
            if name == b"Filter" {
                if found.is_some() {
                    bail!("duplicate PDF /Filter entry in stream header");
                }
                let (filter, after_val) = parse_filter_value(header, after_name)?;
                found = Some(filter);
                idx = after_val;
                continue;
            }
            if name == b"DecodeParms" {
                has_decode_parms = true;
            }
            idx = after_name;
            continue;
        }
        idx = idx.saturating_add(1);
    }
    if has_decode_parms {
        return Ok(FilterSpec::Undecided);
    }
    Ok(found.unwrap_or_else(|| FilterSpec::Supported(Vec::new())))
}

fn stream_xobject_subtype(header: &[u8]) -> (bool, bool) {
    let mut idx = skip_pdf_ws(header, 0);
    if idx.checked_add(2).and_then(|end| header.get(idx..end)) == Some(b"<<") {
        idx = idx.saturating_add(2);
    }
    let mut depth: usize = 0;
    let mut is_form = false;
    let mut is_image = false;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
                continue;
            }
            _ => {}
        }
        let pair = idx.checked_add(2).and_then(|end| header.get(idx..end));
        if pair == Some(b"<<") {
            depth = depth.saturating_add(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            depth = depth.saturating_sub(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if depth == 0
            && header.get(idx).copied() == Some(b'/')
            && let Some((name, after_name)) = parse_pdf_name(header, idx)
        {
            if name == b"Subtype" {
                let val_start = skip_pdf_ws(header, after_name);
                if let Some((subtype, after_sub)) = parse_pdf_name(header, val_start) {
                    if subtype == b"Form" {
                        is_form = true;
                    } else if subtype == b"Image" {
                        is_image = true;
                    }
                    idx = after_sub;
                    continue;
                }
            }
            idx = after_name;
            continue;
        }
        idx = idx.saturating_add(1);
    }
    (is_form, is_image)
}

fn decode_ascii_hex(input: &[u8], cap: u64, is_total_cap: bool) -> Result<Vec<u8>, DecodeErr> {
    let mut out = Vec::new();
    let mut high: Option<u8> = None;
    for &b in input {
        if is_pdf_ws(b) {
            continue;
        }
        if b == b'>' {
            break;
        }
        let Some(nibble) = hex_nibble(b) else {
            return Err(DecodeErr::Corrupt {
                err: anyhow::anyhow!("invalid byte in PDF ASCIIHexDecode stream"),
                produced: u64::try_from(out.len()).unwrap_or(u64::MAX),
            });
        };
        if let Some(hi) = high.take() {
            if u64::try_from(out.len()).unwrap_or(u64::MAX) >= cap {
                return Err(DecodeErr::LimitExceeded(limit_error(is_total_cap)));
            }
            out.push((hi << 4) | nibble);
        } else {
            high = Some(nibble);
        }
    }
    if let Some(hi) = high {
        if u64::try_from(out.len()).unwrap_or(u64::MAX) >= cap {
            return Err(DecodeErr::LimitExceeded(limit_error(is_total_cap)));
        }
        out.push(hi << 4);
    }
    Ok(out)
}

fn push_ascii85_bytes(
    out: &mut Vec<u8>,
    bytes: &[u8],
    cap: u64,
    is_total_cap: bool,
) -> Result<(), DecodeErr> {
    let next_len = out.len().saturating_add(bytes.len());
    if u64::try_from(next_len).unwrap_or(u64::MAX) >= cap {
        return Err(DecodeErr::LimitExceeded(limit_error(is_total_cap)));
    }
    out.extend_from_slice(bytes);
    Ok(())
}

fn decode_ascii85_tuple(group: &[u8; 5], produced: u64) -> Result<u32, DecodeErr> {
    let mut acc: u64 = 0;
    for &d in group {
        acc = acc.saturating_mul(85).saturating_add(u64::from(d));
    }
    u32::try_from(acc).map_err(|_| DecodeErr::Corrupt {
        err: anyhow::anyhow!("overflow in PDF ASCII85Decode tuple"),
        produced,
    })
}

fn decode_ascii85(input: &[u8], cap: u64, is_total_cap: bool) -> Result<Vec<u8>, DecodeErr> {
    let mut out = Vec::new();
    let mut group = [0u8; 5];
    let mut count: usize = 0;
    let mut idx: usize = 0;
    while let Some(&b) = input.get(idx) {
        idx = idx.saturating_add(1);
        if is_pdf_ws(b) {
            continue;
        }
        if b == b'~' {
            let mut eod_idx = idx;
            while let Some(&wb) = input.get(eod_idx) {
                if is_pdf_ws(wb) {
                    eod_idx = eod_idx.saturating_add(1);
                } else {
                    break;
                }
            }
            if input.get(eod_idx).copied() != Some(b'>') {
                return Err(DecodeErr::Corrupt {
                    err: anyhow::anyhow!("malformed EOD marker in PDF ASCII85Decode stream"),
                    produced: u64::try_from(out.len()).unwrap_or(u64::MAX),
                });
            }
            break;
        }
        if b == b'z' {
            if count != 0 {
                return Err(DecodeErr::Corrupt {
                    err: anyhow::anyhow!("unexpected 'z' inside PDF ASCII85Decode tuple"),
                    produced: u64::try_from(out.len()).unwrap_or(u64::MAX),
                });
            }
            push_ascii85_bytes(&mut out, &[0u8; 4], cap, is_total_cap)?;
            continue;
        }
        if !(b'!'..=b'u').contains(&b) {
            return Err(DecodeErr::Corrupt {
                err: anyhow::anyhow!("invalid byte in PDF ASCII85Decode stream"),
                produced: u64::try_from(out.len()).unwrap_or(u64::MAX),
            });
        }
        let digit = b.saturating_sub(b'!');
        if let Some(slot) = group.get_mut(count) {
            *slot = digit;
        }
        count = count.saturating_add(1);
        if count == 5 {
            let val = decode_ascii85_tuple(&group, u64::try_from(out.len()).unwrap_or(u64::MAX))?;
            push_ascii85_bytes(&mut out, &val.to_be_bytes(), cap, is_total_cap)?;
            count = 0;
        }
    }
    if count == 1 {
        return Err(DecodeErr::Corrupt {
            err: anyhow::anyhow!("truncated PDF ASCII85Decode tuple"),
            produced: u64::try_from(out.len()).unwrap_or(u64::MAX),
        });
    }
    if count > 1 {
        for slot in group.iter_mut().skip(count) {
            *slot = 84;
        }
        let val = decode_ascii85_tuple(&group, u64::try_from(out.len()).unwrap_or(u64::MAX))?;
        let emit = count.saturating_sub(1);
        let bytes = val.to_be_bytes();
        if let Some(slice) = bytes.get(..emit) {
            push_ascii85_bytes(&mut out, slice, cap, is_total_cap)?;
        }
    }
    Ok(out)
}

fn decode_flate(input: &[u8], cap: u64, is_total_cap: bool) -> Result<Vec<u8>, DecodeErr> {
    let mut inflated = Vec::new();
    if let Err(err) = flate2::read::ZlibDecoder::new(input)
        .take(cap)
        .read_to_end(&mut inflated)
        .context("decompressing PDF FlateDecode stream during precheck")
    {
        return Err(DecodeErr::Corrupt {
            err,
            produced: u64::try_from(inflated.len()).unwrap_or(u64::MAX),
        });
    }
    if u64::try_from(inflated.len()).unwrap_or(u64::MAX) >= cap {
        return Err(DecodeErr::LimitExceeded(limit_error(is_total_cap)));
    }
    Ok(inflated)
}

fn decode_stream_with_budget(
    header: &[u8],
    payload: &[u8],
    remaining_total: &mut u64,
    allow_corrupt_undecided: bool,
) -> Result<StreamDecode> {
    let filters = match parse_stream_filter(header)? {
        FilterSpec::Undecided => return Ok(StreamDecode::Undecided),
        FilterSpec::Supported(list) => list,
    };
    if filters.is_empty() {
        let len = u64::try_from(payload.len()).unwrap_or(u64::MAX);
        if len >= MAX_PRECHECK_INFLATE_BYTES {
            return Err(limit_error(false));
        }
        if len >= *remaining_total {
            return Err(limit_error(true));
        }
        *remaining_total = remaining_total.saturating_sub(len);
        return Ok(StreamDecode::Decoded(payload.to_vec()));
    }
    let mut current: Option<Vec<u8>> = None;
    for filter in filters {
        let is_total_cap = *remaining_total < MAX_PRECHECK_INFLATE_BYTES;
        let cap = MAX_PRECHECK_INFLATE_BYTES.min(*remaining_total);
        if cap == 0 {
            return Err(limit_error(true));
        }
        let input = current.as_deref().unwrap_or(payload);
        let stage = match filter {
            SupportedFilter::Flate => decode_flate(input, cap, is_total_cap),
            SupportedFilter::Ascii85 => decode_ascii85(input, cap, is_total_cap),
            SupportedFilter::AsciiHex => decode_ascii_hex(input, cap, is_total_cap),
        };
        match stage {
            Ok(decoded) => {
                let produced = u64::try_from(decoded.len()).unwrap_or(u64::MAX);
                *remaining_total = remaining_total.saturating_sub(produced);
                current = Some(decoded);
            }
            Err(DecodeErr::LimitExceeded(err)) => {
                *remaining_total = 0;
                return Err(err);
            }
            Err(DecodeErr::Corrupt { err, produced }) => {
                *remaining_total = remaining_total.saturating_sub(produced);
                if allow_corrupt_undecided {
                    return Ok(StreamDecode::Undecided);
                }
                return Err(err);
            }
        }
    }
    Ok(StreamDecode::Decoded(current.unwrap_or_default()))
}

#[cfg(test)]
pub(super) fn decode_stream_for_precheck(header: &[u8], payload: &[u8]) -> Result<StreamDecode> {
    let mut remaining = MAX_PRECHECK_TOTAL_BYTES;
    decode_stream_with_budget(header, payload, &mut remaining, false)
}

#[derive(Default)]
struct ObjStmHeader {
    is_objstm: bool,
    n: Option<usize>,
    first: Option<usize>,
    undecided: bool,
    n_or_first_invalid: bool,
}

fn parse_objstm_header(header: &[u8]) -> ObjStmHeader {
    let mut out = ObjStmHeader::default();
    let mut idx = skip_pdf_ws(header, 0);
    let has_open_dict = idx.checked_add(2).and_then(|end| header.get(idx..end)) == Some(b"<<");
    if has_open_dict {
        idx = idx.saturating_add(2);
    }
    let mut depth: usize = 0;
    let mut seen_n = false;
    let mut seen_first = false;
    while idx < header.len() {
        match header.get(idx).copied() {
            Some(b'%') => {
                idx = skip_pdf_comment(header, idx);
                continue;
            }
            Some(b'(') => {
                idx = skip_pdf_literal_string(header, idx);
                continue;
            }
            _ => {}
        }
        let pair = idx.checked_add(2).and_then(|end| header.get(idx..end));
        if pair == Some(b"<<") {
            depth = depth.saturating_add(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            if depth == 0 && has_open_dict {
                break;
            }
            depth = depth.saturating_sub(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if header.get(idx).copied() == Some(b'<') {
            match skip_pdf_hex_string(header, idx) {
                Some(next) => idx = next,
                None => {
                    out.undecided = true;
                    break;
                }
            }
            continue;
        }
        if depth == 0
            && header.get(idx).copied() == Some(b'/')
            && let Some((name, after_name)) = parse_pdf_name(header, idx)
        {
            let val_start = skip_pdf_ws(header, after_name);
            if name == b"Type" {
                if let Some((ty, after_ty)) = parse_pdf_name(header, val_start) {
                    if ty == b"ObjStm" {
                        out.is_objstm = true;
                        idx = after_ty;
                        continue;
                    }
                    idx = val_start;
                    continue;
                }
                out.undecided = true;
            } else if name == b"N" {
                if seen_n {
                    out.n_or_first_invalid = true;
                }
                seen_n = true;
                if let Some((_, after_ref)) = parse_indirect_ref(header, val_start) {
                    out.n_or_first_invalid = true;
                    idx = after_ref;
                    continue;
                }
                if let Some((val, after_val)) = parse_u32_token(header, val_start)
                    && is_pdf_boundary(header, after_val)
                {
                    out.n = usize::try_from(val).ok();
                    idx = after_val;
                    continue;
                }
            } else if name == b"First" {
                if seen_first {
                    out.n_or_first_invalid = true;
                }
                seen_first = true;
                if let Some((_, after_ref)) = parse_indirect_ref(header, val_start) {
                    out.n_or_first_invalid = true;
                    idx = after_ref;
                    continue;
                }
                if let Some((val, after_val)) = parse_u32_token(header, val_start)
                    && is_pdf_boundary(header, after_val)
                {
                    out.first = usize::try_from(val).ok();
                    idx = after_val;
                    continue;
                }
            }
            idx = val_start;
            continue;
        }
        idx = idx.saturating_add(1);
    }
    out
}

fn parse_objstm_objects(decoded: &[u8], n: usize, first: usize) -> Option<Vec<(u32, &[u8])>> {
    if n == 0 {
        return Some(Vec::new());
    }
    if n > MAX_OBJSTM_OBJECTS || first > decoded.len() {
        return None;
    }
    let index_bytes = decoded.get(..first)?;
    let mut entries: Vec<(u32, usize)> = Vec::new();
    let mut cur = 0usize;
    for _ in 0..n {
        cur = skip_pdf_ws(index_bytes, cur);
        let (obj_num, after_obj) = parse_u32_token(index_bytes, cur)?;
        if !is_pdf_boundary(index_bytes, after_obj) {
            return None;
        }
        let off_start = skip_pdf_ws(index_bytes, after_obj);
        let (rel_off_u32, after_off) = parse_u32_token(index_bytes, off_start)?;
        if !is_pdf_boundary(index_bytes, after_off) {
            return None;
        }
        let abs_off = first.checked_add(usize::try_from(rel_off_u32).ok()?)?;
        if abs_off > decoded.len() {
            return None;
        }
        if let Some(&(_, prev_off)) = entries.last()
            && abs_off < prev_off
        {
            return None;
        }
        entries.push((obj_num, abs_off));
        cur = after_off;
    }
    let mut out = Vec::with_capacity(entries.len());
    for (i, &(obj_num, start)) in entries.iter().enumerate() {
        let end = entries
            .get(i.saturating_add(1))
            .map(|&(_, next_start)| next_start)
            .unwrap_or(decoded.len());
        let body = decoded.get(start..end)?;
        out.push((obj_num, body));
    }
    Some(out)
}

fn add_weighted_edge(
    weighted: &mut HashMap<u32, HashMap<u32, usize>>,
    from: u32,
    to: u32,
    count: usize,
    remaining_edges: &mut usize,
) -> bool {
    if *remaining_edges == 0 {
        return false;
    }
    *remaining_edges = remaining_edges.saturating_sub(1);
    let entry = weighted.entry(from).or_default().entry(to).or_insert(0);
    *entry = entry.saturating_add(count);
    true
}

/// Resolve a `/XObject` name for `start` by checking `start`'s own `/XObject` map (when
/// `include_self` is true) and otherwise walking inherited parent `/Resources` along `/XObject`
/// edges (BFS with cycle protection and a bounded step budget so malformed graphs fail closed).
fn resolve_xobject_name_inherited(
    start: u32,
    name: &[u8],
    include_self: bool,
    obj_xobjects: &HashMap<u32, HashMap<Vec<u8>, u32>>,
    xobject_parents: &HashMap<u32, Vec<u32>>,
    remaining_steps: &mut usize,
) -> Result<Vec<u32>> {
    if include_self && let Some(&target) = obj_xobjects.get(&start).and_then(|m| m.get(name)) {
        return Ok(vec![target]);
    }
    let mut resolved = Vec::new();
    let mut visited: HashSet<u32> = HashSet::new();
    visited.insert(start);
    let mut queue = std::collections::VecDeque::new();
    if let Some(parents) = xobject_parents.get(&start) {
        for &p in parents {
            if visited.insert(p) {
                queue.push_back(p);
            }
        }
    }
    while let Some(anc) = queue.pop_front() {
        let Some(next_budget) = remaining_steps.checked_sub(1) else {
            bail!(
                "PDF Form XObject resource inheritance exceeds visit budget ({MAX_PAGE_OBJECT_VISITS})"
            );
        };
        *remaining_steps = next_budget;
        if let Some(&target) = obj_xobjects.get(&anc).and_then(|m| m.get(name)) {
            if !resolved.contains(&target) {
                resolved.push(target);
            }
            continue;
        }
        if let Some(parents) = xobject_parents.get(&anc) {
            for &p in parents {
                if visited.insert(p) {
                    queue.push_back(p);
                }
            }
        }
    }
    Ok(resolved)
}

/// Reject PDFs whose Form XObject reference graph contains a cycle or expands past
/// `MAX_PAGE_OBJECT_VISITS` before calling into C++ PDFium (which expands DAGs inside
/// `FPDF_LoadPage` before Rust's object visitor runs).
///
/// Returns `Ok(PrecheckOutcome::Undecided)` when a stream filter or object stream cannot be
/// inspected so the caller can fall back to the out-of-process helper.
pub(super) fn check_form_xobject_expansion_budget(bytes: &[u8]) -> Result<PrecheckOutcome> {
    let (objects, ambiguous_endobj) = scan_indirect_objects_checked(bytes);
    let mut obj_xobjects: HashMap<u32, HashMap<Vec<u8>, u32>> = HashMap::new();
    let mut dict_maps: HashMap<u32, HashMap<Vec<u8>, u32>> = HashMap::new();
    let mut array_refs: HashMap<u32, Vec<(u32, usize)>> = HashMap::new();
    let mut indirect_xobj_refs: HashMap<u32, HashSet<u32>> = HashMap::new();
    let mut indirect_res_refs: HashMap<u32, HashSet<u32>> = HashMap::new();
    let mut content_owners: HashMap<u32, HashMap<u32, usize>> = HashMap::new();
    let mut streams: Vec<(u32, &[u8], &[u8])> = Vec::new();
    let mut do_calls: HashMap<u32, HashMap<Vec<u8>, usize>> = HashMap::new();
    let mut remaining_total_bytes = MAX_PRECHECK_TOTAL_BYTES;
    let mut undecided = ambiguous_endobj;
    let mut total_objstm_objects: usize = 0;

    let ingest_object_header =
        |obj_num: u32,
         header: &[u8],
         is_non_stream: bool,
         obj_xobjects: &mut HashMap<u32, HashMap<Vec<u8>, u32>>,
         dict_maps: &mut HashMap<u32, HashMap<Vec<u8>, u32>>,
         array_refs: &mut HashMap<u32, Vec<(u32, usize)>>,
         indirect_xobj_refs: &mut HashMap<u32, HashSet<u32>>,
         indirect_res_refs: &mut HashMap<u32, HashSet<u32>>,
         content_owners: &mut HashMap<u32, HashMap<u32, usize>>| {
            let (inline, indirect) = parse_xobject_entries(header);
            if !inline.is_empty() {
                let map = obj_xobjects.entry(obj_num).or_default();
                for (name, target) in inline {
                    map.insert(name, target);
                }
            }
            if !indirect.is_empty() {
                indirect_xobj_refs
                    .entry(obj_num)
                    .or_default()
                    .extend(indirect);
            }
            let res_refs = parse_resources_refs(header);
            if !res_refs.is_empty() {
                indirect_res_refs
                    .entry(obj_num)
                    .or_default()
                    .extend(res_refs);
            }
            for content_obj in parse_contents_refs(header) {
                let entry = content_owners
                    .entry(content_obj)
                    .or_default()
                    .entry(obj_num)
                    .or_insert(0);
                *entry = entry.saturating_add(1);
            }
            if is_non_stream {
                let top_refs = parse_dict_name_refs(header);
                if !top_refs.is_empty() {
                    let map = dict_maps.entry(obj_num).or_default();
                    for (name, target) in top_refs {
                        map.insert(name, target);
                    }
                }
                let mut arr = parse_indirect_ref_array_body(header);
                if !arr.is_empty() {
                    arr.sort_unstable();
                    let mut merged: Vec<(u32, usize)> = Vec::new();
                    for id in arr {
                        if let Some((last_id, count)) = merged.last_mut()
                            && *last_id == id
                        {
                            *count = count.saturating_add(1);
                        } else {
                            merged.push((id, 1));
                        }
                    }
                    array_refs.insert(obj_num, merged);
                }
            }
        };

    for (obj_num, body) in objects {
        let (header, stream_payload) = match extract_stream_payload(body) {
            StreamExtract::Found(h, p) => (h, Some(p)),
            StreamExtract::Ambiguous => {
                undecided = true;
                (body, None)
            }
            StreamExtract::None => (body, None),
        };
        ingest_object_header(
            obj_num,
            header,
            stream_payload.is_none(),
            &mut obj_xobjects,
            &mut dict_maps,
            &mut array_refs,
            &mut indirect_xobj_refs,
            &mut indirect_res_refs,
            &mut content_owners,
        );
        let objstm = parse_objstm_header(header);
        if objstm.is_objstm {
            let Some(payload) = stream_payload else {
                undecided = true;
                continue;
            };
            if objstm.undecided || objstm.n_or_first_invalid {
                undecided = true;
                continue;
            }
            let (Some(n), Some(first)) = (objstm.n, objstm.first) else {
                undecided = true;
                continue;
            };
            if total_objstm_objects.saturating_add(n) > MAX_OBJSTM_OBJECTS {
                bail!("PDF object stream count exceeds precheck limit ({MAX_OBJSTM_OBJECTS})");
            }
            match decode_stream_with_budget(header, payload, &mut remaining_total_bytes, true)? {
                StreamDecode::Undecided => {
                    undecided = true;
                }
                StreamDecode::Decoded(decoded) => {
                    let Some(inner_objs) = parse_objstm_objects(&decoded, n, first) else {
                        undecided = true;
                        continue;
                    };
                    total_objstm_objects = total_objstm_objects.saturating_add(inner_objs.len());
                    for (inner_num, inner_body) in inner_objs {
                        if parse_objstm_header(inner_body).is_objstm {
                            undecided = true;
                            continue;
                        }
                        ingest_object_header(
                            inner_num,
                            inner_body,
                            true,
                            &mut obj_xobjects,
                            &mut dict_maps,
                            &mut array_refs,
                            &mut indirect_xobj_refs,
                            &mut indirect_res_refs,
                            &mut content_owners,
                        );
                    }
                }
            }
            continue;
        }
        if let Some(payload) = stream_payload {
            if objstm.undecided {
                undecided = true;
                continue;
            }
            streams.push((obj_num, header, payload));
        } else if objstm.undecided {
            undecided = true;
        }
    }

    // Expand indirect `/Contents N 0 R` where N is an array of content stream references without
    // materializing a Cartesian product or overflowing memory on dense fan-in/fan-out graphs.
    let mut remaining_edges: usize = MAX_CONTENT_OWNER_PAIRS;
    let array_content_objs: Vec<u32> = array_refs
        .keys()
        .filter(|k| content_owners.contains_key(*k))
        .copied()
        .collect();
    for content_obj in array_content_objs {
        let Some(targets) = array_refs.get(&content_obj) else {
            continue;
        };
        let Some(owners) = content_owners.get(&content_obj) else {
            continue;
        };
        let pair_count = owners.len().saturating_mul(targets.len());
        if pair_count > remaining_edges {
            return Ok(PrecheckOutcome::Undecided);
        }
        remaining_edges = remaining_edges.saturating_sub(pair_count);
        let owners_copy: Vec<(u32, usize)> = owners.iter().map(|(&o, &c)| (o, c)).collect();
        for &(target, target_count) in targets {
            let target_owners = content_owners.entry(target).or_default();
            for &(owner, owner_count) in &owners_copy {
                let entry = target_owners.entry(owner).or_insert(0);
                *entry = entry.saturating_add(owner_count.saturating_mul(target_count));
            }
        }
    }

    for (obj_num, refs) in indirect_xobj_refs {
        for dict_obj in refs {
            if let Some(entries) = dict_maps.get(&dict_obj) {
                let map = obj_xobjects.entry(obj_num).or_default();
                for (name, target) in entries {
                    map.entry(name.clone()).or_insert(*target);
                }
            }
        }
    }

    for (obj_num, res_refs) in indirect_res_refs {
        for res_obj in res_refs {
            if res_obj == obj_num {
                continue;
            }
            if let Some(entries) = obj_xobjects.get(&res_obj).cloned() {
                let map = obj_xobjects.entry(obj_num).or_default();
                for (name, target) in entries {
                    map.entry(name).or_insert(target);
                }
            }
        }
    }

    let mut xobject_targets: HashSet<u32> = HashSet::new();
    let mut xobject_parents: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut defined_xobject_names: HashSet<Vec<u8>> = HashSet::new();
    for (&parent, map) in &obj_xobjects {
        for (name, &child) in map {
            defined_xobject_names.insert(name.clone());
            xobject_targets.insert(child);
            if child != parent {
                let parents = xobject_parents.entry(child).or_default();
                if !parents.contains(&parent) {
                    parents.push(parent);
                }
            }
        }
    }

    for (obj_num, header, payload) in streams {
        let is_content = content_owners.contains_key(&obj_num);
        let (is_form, is_image) = stream_xobject_subtype(header);
        let is_xobject_target = xobject_targets.contains(&obj_num);
        if !(is_content || is_form || (is_xobject_target && !is_image)) {
            continue;
        }
        let decoded =
            match decode_stream_with_budget(header, payload, &mut remaining_total_bytes, false)? {
                StreamDecode::Decoded(bytes) => bytes,
                StreamDecode::Undecided => {
                    undecided = true;
                    continue;
                }
            };
        let calls = count_do_invocations(&decoded);
        if !calls.is_empty() {
            do_calls.insert(obj_num, calls);
        }
    }

    let mut weighted: HashMap<u32, HashMap<u32, usize>> = HashMap::new();
    let mut remaining_inherit_steps: usize = 1_000_000;
    for (&obj_num, calls) in &do_calls {
        let local_map = obj_xobjects.get(&obj_num);
        let owners = content_owners.get(&obj_num);
        for (name, &count) in calls {
            if !defined_xobject_names.contains(name) {
                continue;
            }
            if let Some(target) = local_map.and_then(|m| m.get(name)).copied() {
                let mut added_self = false;
                if let Some(owner_list) = owners {
                    if owner_list.len() > remaining_edges {
                        return Ok(PrecheckOutcome::Undecided);
                    }
                    for (&owner, &owner_count) in owner_list {
                        let total_count = count.saturating_mul(owner_count);
                        if !add_weighted_edge(
                            &mut weighted,
                            owner,
                            target,
                            total_count,
                            &mut remaining_edges,
                        ) {
                            return Ok(PrecheckOutcome::Undecided);
                        }
                        added_self |= owner == obj_num;
                    }
                }
                if !added_self
                    && (owners.is_none()
                        || target == obj_num
                        || xobject_parents.contains_key(&obj_num))
                    && !add_weighted_edge(
                        &mut weighted,
                        obj_num,
                        target,
                        count,
                        &mut remaining_edges,
                    )
                {
                    return Ok(PrecheckOutcome::Undecided);
                }
                continue;
            }
            if let Some(owner_list) = owners {
                for (&owner, &owner_count) in owner_list {
                    let total_count = count.saturating_mul(owner_count);
                    for target in resolve_xobject_name_inherited(
                        owner,
                        name,
                        true,
                        &obj_xobjects,
                        &xobject_parents,
                        &mut remaining_inherit_steps,
                    )? {
                        if !add_weighted_edge(
                            &mut weighted,
                            owner,
                            target,
                            total_count,
                            &mut remaining_edges,
                        ) {
                            return Ok(PrecheckOutcome::Undecided);
                        }
                    }
                }
            }
            if xobject_parents.contains_key(&obj_num) {
                for target in resolve_xobject_name_inherited(
                    obj_num,
                    name,
                    false,
                    &obj_xobjects,
                    &xobject_parents,
                    &mut remaining_inherit_steps,
                )? {
                    if !add_weighted_edge(
                        &mut weighted,
                        obj_num,
                        target,
                        count,
                        &mut remaining_edges,
                    ) {
                        return Ok(PrecheckOutcome::Undecided);
                    }
                }
            }
        }
    }

    if weighted.is_empty() {
        return Ok(if undecided {
            PrecheckOutcome::Undecided
        } else {
            PrecheckOutcome::Safe
        });
    }

    let edges: HashMap<u32, Vec<(u32, usize)>> = weighted
        .into_iter()
        .map(|(node, map)| (node, map.into_iter().collect()))
        .collect();

    #[derive(Clone, Copy)]
    enum VisitState {
        Visiting,
        Done(usize),
    }

    let mut states: HashMap<u32, VisitState> = HashMap::new();
    for &start in edges.keys() {
        if states.contains_key(&start) {
            continue;
        }
        let mut stack: Vec<(u32, usize)> = vec![(start, 0)];
        while let Some((node, next_idx)) = stack.last_mut() {
            let current = *node;
            if *next_idx == 0 && !states.contains_key(&current) {
                states.insert(current, VisitState::Visiting);
            }
            let next_edge = edges
                .get(&current)
                .and_then(|list| list.get(*next_idx))
                .copied();
            if let Some((child, _weight)) = next_edge {
                *next_idx = next_idx.saturating_add(1);
                match states.get(&child).copied() {
                    Some(VisitState::Visiting) => {
                        bail!(
                            "PDF Form XObject cycle exceeds visit budget ({MAX_PAGE_OBJECT_VISITS})"
                        );
                    }
                    Some(VisitState::Done(_)) => {}
                    None => stack.push((child, 0)),
                }
            } else {
                stack.pop();
                let mut total: usize = 1;
                if let Some(list) = edges.get(&current) {
                    for &(child, weight) in list {
                        let child_total = match states.get(&child).copied() {
                            Some(VisitState::Done(v)) => v,
                            _ => 1,
                        };
                        total = total.saturating_add(weight.saturating_mul(child_total));
                    }
                }
                if total > MAX_PAGE_OBJECT_VISITS {
                    bail!(
                        "PDF Form XObject expansion exceeds visit budget ({MAX_PAGE_OBJECT_VISITS})"
                    );
                }
                states.insert(current, VisitState::Done(total));
            }
        }
    }

    Ok(if undecided {
        PrecheckOutcome::Undecided
    } else {
        PrecheckOutcome::Safe
    })
}
