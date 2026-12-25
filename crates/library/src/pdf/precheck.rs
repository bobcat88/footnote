//! Pure-Rust precheck of a PDF's Form XObject graph, run before any byte reaches C++ PDFium. No PDFium dependency.

use super::MAX_PAGE_OBJECT_VISITS;
use anyhow::{Context, Result, bail};
use std::{
    collections::{HashMap, HashSet},
    io::Read,
};

pub(super) const MAX_PRECHECK_INFLATE_BYTES: u64 = 262_144;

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
    let opener = start.checked_add(2)?;
    if bytes.get(start..opener) != Some(b"<<") {
        return None;
    }
    let mut idx = opener;
    let mut depth: usize = 1;
    while idx < bytes.len() {
        let pair_end = idx.checked_add(2);
        let pair = pair_end.and_then(|end| bytes.get(idx..end));
        if pair == Some(b"<<") {
            depth = depth.saturating_add(1);
            idx = idx.saturating_add(2);
            continue;
        }
        if pair == Some(b">>") {
            depth = depth.checked_sub(1)?;
            if depth == 0 {
                let inner = bytes.get(opener..idx)?;
                return Some((inner, idx.saturating_add(2)));
            }
            idx = idx.saturating_add(2);
            continue;
        }
        idx = idx.saturating_add(1);
    }
    None
}

fn parse_dict_name_refs(bytes: &[u8]) -> Vec<(Vec<u8>, u32)> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while idx < bytes.len() {
        let Some(pos) = find_subslice(bytes, b"/", idx) else {
            break;
        };
        if let Some((name, after_name)) = parse_pdf_name(bytes, pos) {
            if let Some((target, after_ref)) = parse_indirect_ref(bytes, after_name) {
                out.push((name, target));
                idx = after_ref;
                continue;
            }
            idx = after_name;
        } else {
            idx = pos.saturating_add(1);
        }
    }
    out
}

fn build_dict_match_table(bytes: &[u8], start: usize) -> HashMap<usize, usize> {
    let mut stack: Vec<usize> = Vec::new();
    let mut matches: HashMap<usize, usize> = HashMap::new();
    let mut idx = start;
    while idx < bytes.len() {
        let pair = idx.checked_add(2).and_then(|end| bytes.get(idx..end));
        if pair == Some(b"<<") {
            stack.push(idx);
            idx = idx.saturating_add(2);
        } else if pair == Some(b">>") {
            if let Some(open_pos) = stack.pop() {
                matches.insert(open_pos, idx);
            }
            idx = idx.saturating_add(2);
        } else {
            idx = idx.saturating_add(1);
        }
    }
    matches
}

pub(super) fn parse_xobject_entries(header: &[u8]) -> (Vec<(Vec<u8>, u32)>, Vec<u32>) {
    let mut inline = Vec::new();
    let mut indirect = Vec::new();
    let mut dict_matches: Option<HashMap<usize, usize>> = None;
    let mut idx = 0usize;
    while let Some(pos) = find_subslice(header, b"/", idx) {
        let Some((name, after_key)) = parse_pdf_name(header, pos) else {
            idx = pos.saturating_add(1);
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
                table.get(&val_start).copied().and_then(|close_pos| {
                    let inner = header.get(val_start.saturating_add(2)..close_pos)?;
                    Some((inner, close_pos.saturating_add(2)))
                })
            } else if let Some(found) = extract_matching_dict_slice(header, val_start) {
                Some(found)
            } else {
                // First unclosed `<<`: precompute all remaining `<<`/`>>` matches in one
                // linear pass so repeated unclosed `/XObject <<` cannot go quadratic (#880).
                dict_matches = Some(build_dict_match_table(header, after_key));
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
            idx = after_key;
        }
    }
    (inline, indirect)
}

fn parse_resources_refs(header: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    while let Some(pos) = find_subslice(header, b"/", idx) {
        if let Some((name, after_name)) = parse_pdf_name(header, pos) {
            if name == b"Resources"
                && let Some((ref_obj, after_ref)) = parse_indirect_ref(header, after_name)
            {
                out.push(ref_obj);
                idx = after_ref;
                continue;
            }
            idx = after_name;
        } else {
            idx = pos.saturating_add(1);
        }
    }
    out
}

fn parse_indirect_ref_array_body(bytes: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let start = skip_pdf_ws(bytes, 0);
    if bytes.get(start).copied() != Some(b'[') {
        return out;
    }
    let Some(close) = find_subslice(bytes, b"]", start.saturating_add(1)) else {
        return out;
    };
    let mut cur = start.saturating_add(1);
    while cur < close {
        if let Some((obj_num, next)) = parse_indirect_ref(bytes, cur) {
            out.push(obj_num);
            cur = next;
        } else {
            cur = cur.saturating_add(1);
        }
    }
    out
}

fn parse_contents_refs(header: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut idx = 0usize;
    let mut no_closing_bracket = false;
    while let Some(pos) = find_subslice(header, b"/", idx) {
        let Some((name, after_key)) = parse_pdf_name(header, pos) else {
            idx = pos.saturating_add(1);
            continue;
        };
        if name != b"Contents" {
            idx = after_key;
            continue;
        }
        let val_start = skip_pdf_ws(header, after_key);
        if header.get(val_start).copied() == Some(b'[') {
            if !no_closing_bracket {
                if let Some(close) = find_subslice(header, b"]", val_start.saturating_add(1)) {
                    let mut cur = val_start.saturating_add(1);
                    while cur < close {
                        if let Some((obj_num, next)) = parse_indirect_ref(header, cur) {
                            out.push(obj_num);
                            cur = next;
                        } else {
                            cur = cur.saturating_add(1);
                        }
                    }
                    idx = close.saturating_add(1);
                    continue;
                }
                no_closing_bracket = true;
            }
        } else if let Some((obj_num, next)) = parse_indirect_ref(header, val_start) {
            out.push(obj_num);
            idx = next;
            continue;
        }
        idx = after_key;
    }
    out
}

fn find_stream_keyword(body: &[u8], start: usize) -> Option<(usize, usize)> {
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
                return Some((pos, after.saturating_add(2)));
            }
            if body.get(after).copied() == Some(b'\n') {
                return Some((pos, after.saturating_add(1)));
            }
            if body.get(after).copied() == Some(b'\r') {
                return Some((pos, after.saturating_add(1)));
            }
        }
        idx = after;
    }
    None
}

fn extract_stream_payload(obj_body: &[u8]) -> Option<(&[u8], &[u8])> {
    let (kw_pos, payload_start) = find_stream_keyword(obj_body, 0)?;
    let end_pos = find_subslice(obj_body, b"endstream", payload_start)?;
    let mut payload_end = end_pos;
    if let Some(prev) = payload_end.checked_sub(1)
        && obj_body.get(prev).copied() == Some(b'\n')
    {
        payload_end = prev;
    }
    if let Some(prev) = payload_end.checked_sub(1)
        && obj_body.get(prev).copied() == Some(b'\r')
    {
        payload_end = prev;
    }
    let header = obj_body.get(..kw_pos)?;
    let payload = obj_body.get(payload_start..payload_end)?;
    Some((header, payload))
}

pub(super) fn scan_indirect_objects(bytes: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let mut idx = 0usize;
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
        let Some(next_endobj) = find_subslice(bytes, b"endobj", after_kw) else {
            break;
        };
        let end_obj = if let Some(prefix) = bytes.get(..next_endobj)
            && let Some((_, s_start)) = find_stream_keyword(prefix, after_kw)
            && let Some(endstream_pos) = find_subslice(bytes, b"endstream", s_start)
        {
            let Some(after_stream_endobj) =
                find_subslice(bytes, b"endobj", endstream_pos.saturating_add(9))
            else {
                break;
            };
            after_stream_endobj
        } else {
            next_endobj
        };
        if let Some(body) = bytes.get(after_kw..end_obj) {
            out.push((obj_num, body));
        }
        idx = end_obj.saturating_add(6);
    }
    out
}

fn count_do_invocations(stream_bytes: &[u8]) -> HashMap<Vec<u8>, usize> {
    let mut counts: HashMap<Vec<u8>, usize> = HashMap::new();
    let mut idx = 0usize;
    while let Some(pos) = find_subslice(stream_bytes, b"/", idx) {
        if let Some((name, after_name)) = parse_pdf_name(stream_bytes, pos) {
            let op_start = skip_pdf_ws(stream_bytes, after_name);
            let op_end = op_start.checked_add(2);
            if op_end.and_then(|end| stream_bytes.get(op_start..end)) == Some(b"Do")
                && op_end.is_some_and(|end| is_pdf_boundary(stream_bytes, end))
            {
                let entry = counts.entry(name).or_insert(0);
                *entry = entry.saturating_add(1);
                idx = op_end.unwrap_or(after_name);
                continue;
            }
            idx = after_name;
        } else {
            idx = pos.saturating_add(1);
        }
    }
    counts
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamFilter {
    None,
    FlateDecode,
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

fn parse_filter_value(header: &[u8], start: usize) -> Result<(StreamFilter, usize)> {
    let val_start = skip_pdf_ws(header, start);
    match header.get(val_start).copied() {
        Some(b'/') => {
            let Some((name, after_name)) = parse_pdf_name(header, val_start) else {
                bail!("malformed PDF /Filter name");
            };
            if name == b"FlateDecode" {
                Ok((StreamFilter::FlateDecode, after_name))
            } else {
                bail!(
                    "unsupported PDF stream filter /{}",
                    String::from_utf8_lossy(&name)
                );
            }
        }
        Some(b'[') => {
            let mut cur = val_start.saturating_add(1);
            let mut filters: Vec<Vec<u8>> = Vec::new();
            loop {
                cur = skip_pdf_ws(header, cur);
                match header.get(cur).copied() {
                    Some(b']') => {
                        cur = cur.saturating_add(1);
                        break;
                    }
                    Some(b'/') => {
                        let Some((name, next)) = parse_pdf_name(header, cur) else {
                            bail!("malformed PDF /Filter array entry");
                        };
                        filters.push(name);
                        cur = next;
                    }
                    _ => {
                        bail!("malformed or unsupported PDF /Filter array");
                    }
                }
            }
            match filters.as_slice() {
                [] => Ok((StreamFilter::None, cur)),
                [only] if only.as_slice() == b"FlateDecode" => Ok((StreamFilter::FlateDecode, cur)),
                [only] => bail!(
                    "unsupported PDF stream filter /{}",
                    String::from_utf8_lossy(only)
                ),
                _ => bail!(
                    "chained PDF stream filters ({} filters) are not supported in precheck",
                    filters.len()
                ),
            }
        }
        _ => bail!("unsupported or indirect PDF /Filter value"),
    }
}

fn parse_stream_filter(header: &[u8]) -> Result<StreamFilter> {
    let mut idx = skip_pdf_ws(header, 0);
    if idx.checked_add(2).and_then(|end| header.get(idx..end)) == Some(b"<<") {
        idx = idx.saturating_add(2);
    }
    let mut depth: usize = 0;
    let mut found: Option<StreamFilter> = None;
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
            if name == b"Filter" {
                if found.is_some() {
                    bail!("duplicate PDF /Filter entry in stream header");
                }
                let (filter, after_val) = parse_filter_value(header, after_name)?;
                found = Some(filter);
                idx = after_val;
                continue;
            }
            idx = after_name;
            continue;
        }
        idx = idx.saturating_add(1);
    }
    Ok(found.unwrap_or(StreamFilter::None))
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

pub(super) fn decode_stream_for_precheck(header: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
    match parse_stream_filter(header)? {
        StreamFilter::None => Ok(payload.to_vec()),
        StreamFilter::FlateDecode => {
            let mut inflated = Vec::new();
            flate2::read::ZlibDecoder::new(payload)
                .take(MAX_PRECHECK_INFLATE_BYTES)
                .read_to_end(&mut inflated)
                .context("decompressing PDF FlateDecode stream during precheck")?;
            if u64::try_from(inflated.len()).unwrap_or(u64::MAX) >= MAX_PRECHECK_INFLATE_BYTES {
                bail!(
                    "PDF stream reached precheck inflation limit ({MAX_PRECHECK_INFLATE_BYTES} bytes)"
                );
            }
            Ok(inflated)
        }
    }
}

fn add_weighted_edge(
    weighted: &mut HashMap<u32, HashMap<u32, usize>>,
    from: u32,
    to: u32,
    count: usize,
) {
    let entry = weighted.entry(from).or_default().entry(to).or_insert(0);
    *entry = entry.saturating_add(count);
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
pub(super) fn check_form_xobject_expansion_budget(bytes: &[u8]) -> Result<()> {
    let objects = scan_indirect_objects(bytes);
    let mut obj_xobjects: HashMap<u32, HashMap<Vec<u8>, u32>> = HashMap::new();
    let mut dict_maps: HashMap<u32, HashMap<Vec<u8>, u32>> = HashMap::new();
    let mut array_refs: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut indirect_xobj_refs: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut indirect_res_refs: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut content_owners: HashMap<u32, Vec<u32>> = HashMap::new();
    let mut streams: Vec<(u32, &[u8], &[u8])> = Vec::new();
    let mut do_calls: HashMap<u32, HashMap<Vec<u8>, usize>> = HashMap::new();

    for (obj_num, body) in objects {
        let (header, stream_payload) = match extract_stream_payload(body) {
            Some((h, p)) => (h, Some(p)),
            None => (body, None),
        };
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
            content_owners.entry(content_obj).or_default().push(obj_num);
        }
        if stream_payload.is_none() {
            let top_refs = parse_dict_name_refs(header);
            if !top_refs.is_empty() {
                let map = dict_maps.entry(obj_num).or_default();
                for (name, target) in top_refs {
                    map.insert(name, target);
                }
            }
            let arr = parse_indirect_ref_array_body(header);
            if !arr.is_empty() {
                array_refs.insert(obj_num, arr);
            }
        }
        if let Some(payload) = stream_payload {
            streams.push((obj_num, header, payload));
        }
    }

    // Expand indirect `/Contents N 0 R` where N is an array of content stream references.
    let indirect_content_expansions: Vec<(u32, Vec<u32>)> = content_owners
        .iter()
        .filter_map(|(&content_obj, owners)| {
            array_refs
                .get(&content_obj)
                .map(|targets| (owners.clone(), targets.clone()))
        })
        .flat_map(|(owners, targets)| {
            targets
                .into_iter()
                .map(move |target| (target, owners.clone()))
        })
        .collect();
    for (target, owners) in indirect_content_expansions {
        content_owners.entry(target).or_default().extend(owners);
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
        let decoded = decode_stream_for_precheck(header, payload)?;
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
                add_weighted_edge(&mut weighted, obj_num, target, count);
                continue;
            }
            if let Some(owner_list) = owners {
                for &owner in owner_list {
                    for target in resolve_xobject_name_inherited(
                        owner,
                        name,
                        true,
                        &obj_xobjects,
                        &xobject_parents,
                        &mut remaining_inherit_steps,
                    )? {
                        add_weighted_edge(&mut weighted, owner, target, count);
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
                    add_weighted_edge(&mut weighted, obj_num, target, count);
                }
            }
        }
    }

    if weighted.is_empty() {
        return Ok(());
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

    Ok(())
}
