//! In-process digital PDF text extraction via dynamically loaded PDFium (ADR 0004, #109).
//!
//! Compiles only the thin pure-Rust `pdfium-render` dynamic FFI wrapper into `footnote`.
//! At runtime, discovers an already-installed PDFium shared library (`pdfium.dll` /
//! `libpdfium.so` / `libpdfium.dylib`) in this order:
//!   1. `FOOTNOTE_PDFIUM_PATH` (explicit file or directory override; empty string disables)
//!   2. `<state>/plugins/pdfium/` (signed `#388` plugin, verified against policy, receipt, and SHA-256)
//!   3. `<state>/modules/pdfium/`
//!   4. `.venv/.../pypdfium2_raw/` (near `FOOTNOTE_PYTHON`, executable, or checkout root)
//!   5. System library search path (non-Windows hosts)
//!
//! When dynamic PDFium is unavailable or any page triggers OCR escalation (scans,
//! low-text watermarked scans, or raster images covering >= 25% of page area), the caller
//! transparently delegates to `tools/extract.py` (`pypdfium2` + `rapidocr-onnxruntime`).
//! Encrypted, malformed, or over-limit PDFs fail closed immediately with zero panics.

use crate::extract::{self, Extraction, Page};
use anyhow::{Context, Result, bail};
use pdfium_render::prelude::*;
use std::{
    collections::{HashMap, HashSet},
    ffi::OsStr,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::SystemTime,
};

pub const PDF_EXTRACTOR: &str = "native-pdfium-v1";
/// Plugin id for the optional signed PDFium shared-library plugin (#388, #650).
pub const PDFIUM_PLUGIN_ID: &str = "pdfium";
/// Plugin ABI version expected by this engine's `pdfium-render` loader.
pub const PDFIUM_ABI_VERSION: u32 = 1;
pub const MAX_PAGES: usize = extract::MAX_PAGES;
pub const MAX_CHARS: usize = extract::MAX_CHARS;
const MAX_UTF8_BYTES: usize = extract::MAX_UTF8_BYTES;
pub const OCR_MIN_TEXT_CHARS: usize = 80;
pub const OCR_IMAGE_AREA_RATIO: f64 = 0.25;
const MAX_FORM_DEPTH: usize = 16;
const MAX_PAGE_OBJECT_VISITS: usize = 10_000;
const MAX_PRECHECK_INFLATE_BYTES: u64 = 262_144;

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

fn parse_xobject_entries(header: &[u8]) -> (Vec<(Vec<u8>, u32)>, Vec<u32>) {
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

fn scan_indirect_objects(bytes: &[u8]) -> Vec<(u32, &[u8])> {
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

fn decode_stream_for_precheck(header: &[u8], payload: &[u8]) -> Result<Vec<u8>> {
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
fn check_form_xobject_expansion_budget(bytes: &[u8]) -> Result<()> {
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

/// Outcome of attempting in-process PDFium extraction.
#[derive(Debug)]
pub enum PdfOutcome {
    /// Digital PDF extracted completely in-process with zero OCR needed.
    Extracted(Extraction),
    /// Dynamic PDFium shared library was not found on this machine.
    Unavailable,
    /// At least one page needs OCR escalation via `tools/extract.py`.
    NeedsOcr,
}

#[must_use]
pub fn is_pdf_ext(ext: &str) -> bool {
    crate::extract::Kind::of(ext) == crate::extract::Kind::Pdf
}

/// Returns `true` if the dynamic PDFium library is loaded and ready in this process.
#[must_use]
pub fn is_available() -> bool {
    pdfium().is_some()
}

/// Process-wide PDFium singleton. `pdfium-render` stores its C bindings in a process-wide
/// `OnceCell`, so dynamic binding happens once per process. Policy is re-checked on every call
/// so a `Forbid` rule added after load applies immediately (#685).
fn pdfium() -> Option<&'static Pdfium> {
    if footnote_core::plugin_verify::check_plugin_policy(PDFIUM_PLUGIN_ID).is_err() {
        return None;
    }
    static PDFIUM: OnceLock<Option<Pdfium>> = OnceLock::new();
    PDFIUM.get_or_init(load_pdfium).as_ref()
}

fn load_pdfium() -> Option<Pdfium> {
    let lib_name = Pdfium::pdfium_platform_library_name();
    let lib_name_str = lib_name.as_os_str();
    let policy_file = footnote_core::config::policy_path();
    let state = footnote_core::state::state_dir().ok();
    let exe = std::env::current_exe().ok();
    let python = std::env::var_os("FOOTNOTE_PYTHON").map(PathBuf::from);
    let env_override = std::env::var_os("FOOTNOTE_PDFIUM_PATH");

    load_pdfium_with(
        policy_file,
        env_override.as_deref(),
        state.as_deref(),
        exe.as_deref(),
        python.as_deref(),
        lib_name_str,
        cfg!(any(debug_assertions, test)),
        try_bind_path,
        || try_system_pdfium(|| Pdfium::bind_to_system_library().ok().map(Pdfium::new)),
    )
}

#[allow(clippy::too_many_arguments)]
fn load_pdfium_with<T>(
    policy_file: Option<PathBuf>,
    env_override: Option<&OsStr>,
    state: Option<&Path>,
    exe: Option<&Path>,
    python: Option<&Path>,
    lib_name: &OsStr,
    allow_unverified_override: bool,
    mut bind_path: impl FnMut(&Path) -> Option<T>,
    bind_system: impl FnOnce() -> Option<T>,
) -> Option<T> {
    // Company policy is checked first: a `Forbid` or unreadable policy fails closed and NEVER
    // falls through to `FOOTNOTE_PDFIUM_PATH`, `.venv`, or system `pdfium` (#685).
    if let Err(why) =
        footnote_core::plugin_verify::check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
    {
        eprintln!("footnote: not loading pdfium: {why}");
        return None;
    }

    // 1. Explicit override via FOOTNOTE_PDFIUM_PATH.
    // An empty value explicitly disables the native loader (used by fallback tests).
    if let Some(raw) = env_override {
        return match resolve_pdfium_override_at(
            state,
            raw,
            lib_name,
            policy_file,
            allow_unverified_override,
        ) {
            Ok(Some(target)) => bind_path(&target),
            Ok(None) => None,
            Err(why) => {
                eprintln!("footnote: refusing FOOTNOTE_PDFIUM_PATH: {why}");
                None
            }
        };
    }

    // 2..4. Ordered local discovery: <state>/plugins/pdfium/ -> <state>/modules/pdfium/ -> .venv/.../pypdfium2_raw/.
    let candidates = discovery_candidates(state, exe, python, lib_name);
    let plugin_candidate = state.map(|s| s.join("plugins").join(PDFIUM_PLUGIN_ID).join(lib_name));
    for path in candidates {
        if plugin_candidate.as_deref() == Some(path.as_path())
            && let Some(state_dir) = state
            && let Err(err) = verify_plugin_pdfium_cached_at(state_dir, &path, policy_file.clone())
        {
            if err.is_policy_refusal() {
                eprintln!(
                    "footnote: not loading pdfium plugin at {}: {err}",
                    path.display()
                );
                return None;
            }
            if std::fs::symlink_metadata(&path).is_ok() {
                eprintln!(
                    "footnote: not loading pdfium plugin at {}: {err}",
                    path.display()
                );
            }
            continue;
        }
        if let Some(instance) = bind_path(&path) {
            return Some(instance);
        }
    }

    bind_system()
}

/// Resolve and validate `FOOTNOTE_PDFIUM_PATH`: empty disables; non-empty enforces company policy,
/// `no_links`, regular-file metadata, and in release builds full receipt + SHA-256 verification (#685).
fn resolve_pdfium_override_at(
    state: Option<&Path>,
    raw: &OsStr,
    lib_name: &OsStr,
    policy_file: Option<PathBuf>,
    allow_unverified_override: bool,
) -> std::result::Result<Option<PathBuf>, String> {
    if raw.is_empty() {
        return Ok(None);
    }
    footnote_core::plugin_verify::check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
        .map_err(|e| e.to_string())?;
    let raw_path = Path::new(raw);
    footnote_core::no_links(raw_path).map_err(|e| format!("{e:#}"))?;
    let target = resolve_override_path(raw_path, lib_name);
    footnote_core::no_links(&target).map_err(|e| format!("{e:#}"))?;
    let meta = std::fs::symlink_metadata(&target)
        .map_err(|_| format!("{} is missing", target.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", target.display()));
    }
    if !allow_unverified_override {
        let state_dir = state.ok_or_else(|| {
            "cannot verify FOOTNOTE_PDFIUM_PATH without a Footnote state directory".to_string()
        })?;
        verify_plugin_pdfium_at(state_dir, &target, policy_file)?;
    }
    Ok(Some(target))
}

fn try_system_pdfium(bind: impl FnOnce() -> Option<Pdfium>) -> Option<Pdfium> {
    // The default Windows DLL search includes the process working directory.
    if cfg!(windows) {
        return None;
    }
    bind()
}

#[cfg(all(test, windows))]
#[test]
fn windows_skips_the_unscoped_pdfium_fallback() {
    assert!(try_system_pdfium(|| panic!("unscoped PDFium lookup")).is_none());
}

fn resolve_override_path(raw: &Path, lib_name: &OsStr) -> PathBuf {
    if !footnote_core::is_link(raw) && raw.is_dir() {
        raw.join(lib_name)
    } else {
        raw.to_path_buf()
    }
}

fn is_safe_library_path(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

#[derive(Hash, PartialEq, Eq)]
struct PdfiumVerifyKey {
    state: PathBuf,
    lib_path: PathBuf,
    lib_len: u64,
    lib_mtime: SystemTime,
    receipt_bytes: Vec<u8>,
}

fn pdfium_verify_cache() -> &'static Mutex<HashSet<PdfiumVerifyKey>> {
    static CACHE: OnceLock<Mutex<HashSet<PdfiumVerifyKey>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashSet::new()))
}

#[cfg(test)]
thread_local! {
    static PDFIUM_VERIFY_CACHE_MISSES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn pdfium_verify_cache_misses() -> usize {
    PDFIUM_VERIFY_CACHE_MISSES.with(std::cell::Cell::get)
}

/// Verify `<state>/plugins/pdfium/<lib>` against company policy, its `installed.json` receipt
/// (id, ABI, engine version, platform), symlink safety, and its recorded SHA-256 without writing.
/// Policy and symlink checks run on every call; the expensive library SHA-256 is cached once per
/// process keyed on library size/mtime and the exact receipt bytes.
fn verify_plugin_pdfium_cached_at(
    state: &Path,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> std::result::Result<(), footnote_core::plugin_verify::VerifyPluginError> {
    use footnote_core::plugin_verify::{VerifyPluginError, check_plugin_policy_at};
    check_plugin_policy_at(policy_file.clone(), PDFIUM_PLUGIN_ID)
        .map_err(VerifyPluginError::Policy)?;
    footnote_core::no_links(lib_path)
        .with_context(|| format!("plugin {PDFIUM_PLUGIN_ID} path failed symlink check"))
        .map_err(VerifyPluginError::Other)?;
    let meta = std::fs::symlink_metadata(lib_path)
        .with_context(|| format!("{} is missing", lib_path.display()))
        .map_err(VerifyPluginError::Other)?;
    if !meta.is_file() {
        return Err(VerifyPluginError::Other(anyhow::anyhow!(
            "{} is not a regular file",
            lib_path.display()
        )));
    }
    let receipt_path = state
        .join("plugins")
        .join(PDFIUM_PLUGIN_ID)
        .join("installed.json");
    const MAX_RECEIPT_BYTES: u64 = 65_536;
    let receipt_bytes = footnote_core::no_links(&receipt_path)
        .ok()
        .and_then(|()| std::fs::symlink_metadata(&receipt_path).ok())
        .filter(|m| m.is_file() && m.len() <= MAX_RECEIPT_BYTES)
        .and_then(|_| std::fs::read(&receipt_path).ok());
    let cache_key = meta
        .modified()
        .ok()
        .zip(receipt_bytes)
        .map(|(lib_mtime, receipt_bytes)| PdfiumVerifyKey {
            state: state.to_path_buf(),
            lib_path: lib_path.to_path_buf(),
            lib_len: meta.len(),
            lib_mtime,
            receipt_bytes,
        });
    if let Some(key) = &cache_key
        && pdfium_verify_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(key)
    {
        return Ok(());
    }
    #[cfg(test)]
    PDFIUM_VERIFY_CACHE_MISSES.with(|c| c.set(c.get().saturating_add(1)));
    footnote_core::plugin_verify::verify_single_file_plugin_at(
        state,
        PDFIUM_PLUGIN_ID,
        PDFIUM_ABI_VERSION,
        env!("CARGO_PKG_VERSION"),
        lib_path,
        policy_file,
    )?;
    if let Some(key) = cache_key {
        let mut cache = pdfium_verify_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 16 {
            cache.clear();
        }
        cache.insert(key);
    }
    Ok(())
}

/// Verify `<state>/plugins/pdfium/<lib>` against company policy, its `installed.json` receipt
/// (id, ABI, engine version, platform), symlink safety, and its recorded SHA-256 without writing.
fn verify_plugin_pdfium_at(
    state: &Path,
    lib_path: &Path,
    policy_file: Option<PathBuf>,
) -> std::result::Result<(), String> {
    verify_plugin_pdfium_cached_at(state, lib_path, policy_file).map_err(|e| e.to_string())
}

fn try_bind_path(path: &Path) -> Option<Pdfium> {
    if !is_safe_library_path(path) {
        return None;
    }
    let absolute = std::path::absolute(path).ok()?;
    #[cfg(windows)]
    let _preloaded = footnote_core::plugin_verify::preload_library_restricted(&absolute).ok()?;
    #[cfg(not(windows))]
    footnote_core::plugin_verify::restrict_dll_search().ok()?;
    Pdfium::bind_to_library(absolute).ok().map(Pdfium::new)
}

/// Build the ordered list of local PDFium shared-library candidate paths from trusted roots only:
/// `<state>/modules/pdfium/` first, then `.venv/.../pypdfium2_raw/` derived from
/// `FOOTNOTE_PYTHON` and the running binary's location / cargo target checkout root.
/// Arbitrary working directories (`cwd` and `cwd.ancestors()`) are never searched, and paths
/// containing symlinked or reparse-point segments are skipped.
fn discovery_candidates(
    state_dir: Option<&Path>,
    exe_path: Option<&Path>,
    footnote_python: Option<&Path>,
    lib_name: &OsStr,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut push_unique = |p: PathBuf| {
        if footnote_core::no_links(&p).is_ok() && !out.contains(&p) {
            out.push(p);
        }
    };

    // Priority 2: <state>/plugins/pdfium/<libname> (signed #388 plugin)
    // Priority 3: <state>/modules/pdfium/<libname> (manual/legacy module path)
    if let Some(state) = state_dir {
        push_unique(state.join("plugins").join(PDFIUM_PLUGIN_ID).join(lib_name));
        push_unique(state.join("modules").join("pdfium").join(lib_name));
    }

    // Priority 3: .venv/.../pypdfium2_raw/<libname>
    let venv_roots = extract::trusted_venv_roots(footnote_python, exe_path);

    for venv in venv_roots {
        if footnote_core::no_links(&venv).is_err() {
            continue;
        }
        // Windows venv layout: <venv>/Lib/site-packages/pypdfium2_raw/<libname>
        push_unique(
            venv.join("Lib")
                .join("site-packages")
                .join("pypdfium2_raw")
                .join(lib_name),
        );
        // Unix venv layout: <venv>/lib/python3.X/site-packages/pypdfium2_raw/<libname>
        let lib_dir = venv.join("lib");
        if footnote_core::no_links(&lib_dir).is_ok()
            && let Ok(entries) = fs::read_dir(&lib_dir)
        {
            let mut py_dirs: Vec<PathBuf> = entries
                .flatten()
                .map(|e| e.path())
                .filter(|p| {
                    p.file_name()
                        .and_then(OsStr::to_str)
                        .is_some_and(|name| name.starts_with("python"))
                        && footnote_core::no_links(p).is_ok()
                })
                .collect();
            py_dirs.sort();
            for py_dir in py_dirs {
                push_unique(
                    py_dir
                        .join("site-packages")
                        .join("pypdfium2_raw")
                        .join(lib_name),
                );
            }
        }
        // Flat site-packages fallback: <venv>/lib/site-packages/pypdfium2_raw/<libname>
        push_unique(
            lib_dir
                .join("site-packages")
                .join("pypdfium2_raw")
                .join(lib_name),
        );
    }

    out
}

/// Normalize PDFium's `\r\n` and bare `\r` line endings to `\n`.
#[must_use]
pub(crate) fn normalize_newlines(s: &str) -> String {
    if !s.contains('\r') {
        return s.to_owned();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' {
            if chars.peek() == Some(&'\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Decide whether a PDF page must be escalated to `tools/extract.py` (`rapidocr-onnxruntime`).
///
/// Mirrors `tools/extract.py::page_needs_ocr`:
/// - Pages with zero extractable text escalate when visual objects are present (scans or
///   vector-outlined text), while completely blank pages do not waste OCR time.
/// - Pages with images escalate ONLY when `text.trim().chars().count() < 80` (catches
///   watermarked scans like 23-char overlays) OR any image covers `>= 25%` of page area
///   (catches embedded raster diagrams), avoiding false 19-26 s OCR on digital academic
///   papers with small figures or logos.
#[cfg(test)]
#[must_use]
fn page_needs_ocr(
    text: &str,
    has_images: bool,
    max_image_area_ratio: f64,
    has_non_text_objects: bool,
) -> bool {
    PageObjectStats {
        has_images,
        max_image_area_ratio,
        has_non_text_objects,
    }
    .needs_ocr(text.trim().chars().count())
}

#[derive(Default)]
struct PageObjectStats {
    has_images: bool,
    max_image_area_ratio: f64,
    has_non_text_objects: bool,
}

impl PageObjectStats {
    /// True once the page is certain to need OCR whatever objects remain.
    ///
    /// Monotone in the object facts: once it returns `true`, finding more objects
    /// cannot turn it back to `false`. The object scan relies on that to stop early.
    #[must_use]
    fn needs_ocr(&self, trimmed_chars: usize) -> bool {
        if trimmed_chars == 0 {
            return self.has_images || self.has_non_text_objects;
        }
        self.has_images
            && (trimmed_chars < OCR_MIN_TEXT_CHARS
                || self.max_image_area_ratio >= OCR_IMAGE_AREA_RATIO)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitOutcome {
    Continue,
    NeedsOcr,
    BudgetExceeded,
}

impl VisitOutcome {
    #[must_use]
    fn escalates_to_ocr(self) -> bool {
        matches!(self, Self::NeedsOcr | Self::BudgetExceeded)
    }
}

/// Scan the page objects, stopping as soon as the OCR decision is settled or a
/// visit/depth cap is reached (#879).
///
/// The flags and the ratio only ever grow and `ocr_decision` is monotone in
/// them, so the first time it turns `true` the final answer is `true` too.
/// Exhausting `MAX_PAGE_OBJECT_VISITS` or `MAX_FORM_DEPTH` halts FFI traversal
/// immediately and escalates to OCR so uninspected objects are never silently skipped.
fn inspect_page_objects(
    page: &PdfPage<'_>,
    page_area: f64,
    trimmed_chars: usize,
) -> Result<VisitOutcome> {
    let mut stats = PageObjectStats::default();
    let mut remaining_visits = MAX_PAGE_OBJECT_VISITS;
    let objects = page.objects();
    visit_objects(objects.as_range().map(|idx| objects.get(idx)), |obj| {
        visit_object(
            obj,
            1.0,
            page_area,
            0,
            trimmed_chars,
            &mut remaining_visits,
            &mut stats,
        )
    })
}

fn consume_page_object_visit(remaining_visits: &mut usize) -> bool {
    let Some(next) = remaining_visits.checked_sub(1) else {
        return false;
    };
    *remaining_visits = next;
    true
}

fn check_form_depth_budget(depth: usize) -> VisitOutcome {
    if depth >= MAX_FORM_DEPTH {
        VisitOutcome::BudgetExceeded
    } else {
        VisitOutcome::Continue
    }
}

fn visit_objects<T>(
    objects: impl Iterator<Item = std::result::Result<T, PdfiumError>>,
    mut visit: impl FnMut(&T) -> Result<VisitOutcome>,
) -> Result<VisitOutcome> {
    for obj in objects {
        let outcome = visit(&obj.context("loading PDF page object")?)?;
        if outcome != VisitOutcome::Continue {
            return Ok(outcome);
        }
    }
    Ok(VisitOutcome::Continue)
}

/// Returns `VisitOutcome::NeedsOcr` once the page is settled as needing OCR, or
/// `VisitOutcome::BudgetExceeded` when the visit or Form XObject depth cap is hit.
fn visit_object(
    obj: &PdfPageObject<'_>,
    area_scale: f64,
    page_area: f64,
    depth: usize,
    trimmed_chars: usize,
    remaining_visits: &mut usize,
    stats: &mut PageObjectStats,
) -> Result<VisitOutcome> {
    if !consume_page_object_visit(remaining_visits) {
        return Ok(VisitOutcome::BudgetExceeded);
    }
    match obj {
        PdfPageObject::Image(img) => {
            stats.has_images = true;
            stats.has_non_text_objects = true;
            if stats.needs_ocr(trimmed_chars) {
                return Ok(VisitOutcome::NeedsOcr);
            }
            let bounds = img.bounds().context("reading PDF image bounds")?;
            let w = f64::from(bounds.width().value).abs();
            let h = f64::from(bounds.height().value).abs();
            let ratio = (w * h * area_scale) / page_area; // lint-ignore: parser-arithmetic - IEEE-754 f64 checked with is_finite() below
            if !ratio.is_finite() {
                bail!("invalid PDF image area");
            }
            stats.max_image_area_ratio = stats.max_image_area_ratio.max(ratio);
            Ok(if stats.needs_ocr(trimmed_chars) {
                VisitOutcome::NeedsOcr
            } else {
                VisitOutcome::Continue
            })
        }
        PdfPageObject::XObjectForm(form) => {
            if check_form_depth_budget(depth) == VisitOutcome::BudgetExceeded {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            if *remaining_visits == 0 && !form.as_range().is_empty() {
                return Ok(VisitOutcome::BudgetExceeded);
            }
            let child_scale = form
                .matrix()
                .ok()
                .map(|m| {
                    let det = (f64::from(m.a()) * f64::from(m.d()) // lint-ignore: parser-arithmetic - IEEE-754 f64 matrix determinant
                        - f64::from(m.b()) * f64::from(m.c())) // lint-ignore: parser-arithmetic - IEEE-754 f64 matrix determinant
                    .abs();
                    if det > 0.0 {
                        area_scale * det // lint-ignore: parser-arithmetic - IEEE-754 f64 scale checked downstream with is_finite()
                    } else {
                        area_scale
                    }
                })
                .unwrap_or(area_scale);
            visit_objects(form.as_range().map(|idx| form.get(idx)), |child| {
                visit_object(
                    child,
                    child_scale,
                    page_area,
                    depth.saturating_add(1),
                    trimmed_chars,
                    remaining_visits,
                    stats,
                )
            })
        }
        PdfPageObject::Text(_) => Ok(VisitOutcome::Continue),
        _ => {
            stats.has_non_text_objects = true;
            Ok(if stats.needs_ocr(trimmed_chars) {
                VisitOutcome::NeedsOcr
            } else {
                VisitOutcome::Continue
            })
        }
    }
}

/// Extract all text from a PDFium page without triggering `pdfium-render`'s rotated-page bug.
///
/// In `pdfium-render 0.9.6`, `PdfPageText::all()` delegates to `inside_rect(page.page_size())`.
/// `page.page_size()` returns rotated visual dimensions (`FPDF_GetPageWidthF` x
/// `FPDF_GetPageHeightF`, e.g. `792x612` for a portrait `612x792` page with `/Rotate 90`),
/// while `FPDFText_GetBoundedText` evaluates coordinates in the unrotated PDF canvas space
/// (`[0, 0, 612, 792]`), clipping any text above `y = 612` (ADR 0004).
///
/// Querying `inside_rect` over an unbounded canvas rectangle (`[-1e9, 1e9]^2`) matches
/// `pypdfium2`'s `get_text_range()` across `/Rotate 90`/`180`/`270`, negative MediaBox
/// origins, and Form XObjects while preserving full UTF-16 surrogate-pair Unicode support,
/// with a `chars()` fallback if `FPDFText_GetBoundedText` ever returns empty on a non-empty
/// text page.
fn extract_page_text(page: &PdfPage<'_>, remaining_chars: usize) -> Result<String> {
    let text_page = page.text().context("loading PDF text page")?;
    if text_page.len() <= 0 {
        return Ok(String::new());
    }
    // Bail before `inside_rect` allocates a string for a text-bomb page (#495).
    if usize::try_from(text_page.len()).map_or(true, |n| n > remaining_chars) {
        bail!("extracted PDF text limit exceeded");
    }
    let unbounded = PdfRect::new(
        PdfPoints::new(-1.0e9),
        PdfPoints::new(-1.0e9),
        PdfPoints::new(1.0e9),
        PdfPoints::new(1.0e9),
    );
    let raw = text_page.inside_rect(unbounded);
    let raw = if raw.is_empty() {
        text_page
            .chars()
            .iter()
            .filter_map(|c| c.unicode_char())
            .collect()
    } else {
        raw
    };
    Ok(normalize_newlines(&raw))
}

fn checked_page_area(width: f32, height: f32) -> Result<f64> {
    let area = (f64::from(width) * f64::from(height)).abs(); // lint-ignore: parser-arithmetic - IEEE-754 f64 checked with is_finite() below
    if !area.is_finite() || area == 0.0 {
        bail!("invalid PDF page area");
    }
    Ok(area)
}

fn load_pdf_page<'a>(pages: &PdfPages<'a>, idx: PdfPageIndex) -> Result<PdfPage<'a>> {
    pages
        .get(idx)
        .with_context(|| format!("loading PDF page {}", idx.saturating_add(1)))
}

/// Attempt to extract a digital PDF in-process via dynamically loaded PDFium.
///
/// - Returns `Ok(PdfOutcome::Unavailable)` when no dynamic PDFium library is installed.
/// - Returns `Ok(PdfOutcome::NeedsOcr)` when any page triggers the OCR escalation rule.
/// - Returns `Err(...)` (fail-closed, zero panics) on password-encrypted, malformed,
///   corrupted, >100-page, or >1,000,000-char PDFs.
pub fn try_extract_pdf(bytes: &[u8]) -> Result<PdfOutcome> {
    let Some(pdfium) = pdfium() else {
        return Ok(PdfOutcome::Unavailable);
    };
    extract_with_pdfium(pdfium, bytes)
}

fn extract_with_pdfium(pdfium: &Pdfium, bytes: &[u8]) -> Result<PdfOutcome> {
    check_form_xobject_expansion_budget(bytes)?;
    let doc = pdfium
        .load_pdf_from_byte_slice(bytes, None)
        .map_err(|err| match err {
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError) => {
                anyhow::anyhow!("encrypted PDF requires a password (PasswordError)")
            }
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::FormatError) => {
                anyhow::anyhow!("malformed or unreadable PDF (FormatError)")
            }
            PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::SecurityError) => {
                anyhow::anyhow!("unsupported PDF security handler (SecurityError)")
            }
            other => anyhow::anyhow!("PDFium failed to open PDF: {other}"),
        })?;

    let pdf_pages = doc.pages();
    let page_count = pdf_pages.len();
    let page_capacity = usize::try_from(page_count)
        .map_err(|_| anyhow::anyhow!("PDF reported negative page count"))?;
    if page_capacity > MAX_PAGES {
        bail!("PDF page limit exceeded ({page_count} > {MAX_PAGES})");
    }

    let mut pages = Vec::with_capacity(page_capacity);
    let mut total_chars: usize = 0;
    let mut total_bytes: usize = 0;

    for idx in 0..page_count {
        let page = load_pdf_page(pdf_pages, idx)?;
        let text = extract_page_text(&page, MAX_CHARS.saturating_sub(total_chars))?;
        let page_area = checked_page_area(page.width().value, page.height().value)?;
        let trimmed_chars = text.trim().chars().count();
        let visit_outcome = inspect_page_objects(&page, page_area, trimmed_chars)?;
        if visit_outcome.escalates_to_ocr() {
            return Ok(PdfOutcome::NeedsOcr);
        }

        total_chars = total_chars.saturating_add(text.chars().count());
        total_bytes = total_bytes.saturating_add(text.len());
        if total_chars > MAX_CHARS || total_bytes > MAX_UTF8_BYTES {
            bail!("extracted PDF text limit exceeded");
        }

        pages.push(Page {
            page: i64::from(idx).saturating_add(1),
            text,
        });
    }

    let extraction = Extraction::from_pages(pages, PDF_EXTRACTOR)?;
    Ok(PdfOutcome::Extracted(extraction))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_pdf(objects: &[Vec<u8>]) -> Vec<u8> {
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::with_capacity(objects.len() + 1);
        offsets.push(0usize);
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", idx + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets.iter().skip(1) {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    fn rotated_form_xobject_pdf() -> Vec<u8> {
        let s5 =
            b"BT /F1 14 Tf 72 720 Td (Main page body text) Tj ET\nq 1 0 0 1 72 680 cm /Fm1 Do Q\n";
        let s6 = b"BT /F1 12 Tf 0 10 Td (Form XObject stamped text) Tj ET\n";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", s5.len()).into_bytes();
        obj5.extend_from_slice(s5);
        obj5.extend_from_slice(b"endstream");

        let mut obj6 = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 300 40] /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n",
            s6.len()
        )
        .into_bytes();
        obj6.extend_from_slice(s6);
        obj6.extend_from_slice(b"endstream");

        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Rotate 90 /Resources << /Font << /F1 4 0 R >> /XObject << /Fm1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ])
    }

    fn french_winansi_pdf() -> Vec<u8> {
        // WinAnsiEncoding bytes for: "Café résumé naïve façade cœur État Çà œuvre"
        let mut stream = Vec::new();
        stream.extend_from_slice(b"BT /F1 12 Tf 72 720 Td (Caf");
        stream.push(0xE9); // é
        stream.extend_from_slice(b" r");
        stream.push(0xE9); // é
        stream.extend_from_slice(b"sum");
        stream.push(0xE9); // é
        stream.extend_from_slice(b" na");
        stream.push(0xEF); // ï
        stream.extend_from_slice(b"ve fa");
        stream.push(0xE7); // ç
        stream.extend_from_slice(b"ade c");
        stream.push(0x9C); // œ
        stream.extend_from_slice(b"ur ");
        stream.push(0xC9); // É
        stream.extend_from_slice(b"tat ");
        stream.push(0xC7); // Ç
        stream.push(0xE0); // à
        stream.extend_from_slice(b" ");
        stream.push(0x8C); // Œ
        stream.extend_from_slice(b"uvre) Tj ET\n");
        let mut obj5 = format!("<< /Length {} >>\nstream\n", stream.len()).into_bytes();
        obj5.extend_from_slice(&stream);
        obj5.extend_from_slice(b"endstream");

        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>".to_vec(),
            obj5,
        ])
    }

    fn pdf_with_text_and_image(text: &str, img_w: u32, img_h: u32) -> Vec<u8> {
        let img_data = [0x80u8; 2 * 2 * 3]; // 2x2 RGB
        let content = format!(
            "BT /F1 8 Tf 36 720 Td ({text}) Tj ET\nq {img_w} 0 0 {img_h} 50 50 cm /Im1 Do Q\n"
        );
        let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        obj5.extend_from_slice(content.as_bytes());
        obj5.extend_from_slice(b"endstream");

        let mut obj6 = format!(
            "<< /Type /XObject /Subtype /Image /Width 2 /Height 2 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Length {} >>\nstream\n",
            img_data.len()
        )
        .into_bytes();
        obj6.extend_from_slice(&img_data);
        obj6.extend_from_slice(b"\nendstream");

        build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            obj6,
        ])
    }

    fn multi_page_pdf(page_count: usize) -> Vec<u8> {
        // Object 1: Catalog, 2: Pages, 3: Font, 4: shared Content stream, 5..: Page objects
        let kids: String = (0..page_count)
            .map(|i| format!("{} 0 R", i + 5))
            .collect::<Vec<_>>()
            .join(" ");
        let content = b"BT /F1 12 Tf 72 720 Td (Page text) Tj ET\n";
        let mut obj4 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        obj4.extend_from_slice(content);
        obj4.extend_from_slice(b"endstream");

        let mut objects = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            format!("<< /Type /Pages /Kids [{kids}] /Count {page_count} >>").into_bytes(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj4,
        ];
        for _ in 0..page_count {
            objects.push(
                b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 3 0 R >> >> /Contents 4 0 R >>"
                    .to_vec(),
            );
        }
        build_pdf(&objects)
    }

    #[test]
    fn normalize_newlines_handles_crlf_cr_and_lf() {
        assert_eq!(normalize_newlines("a\r\nb\rc\nd\r\n"), "a\nb\nc\nd\n");
        assert_eq!(normalize_newlines("café\névénement"), "café\névénement");
    }

    #[test]
    fn ocr_escalation_rule_distinguishes_digital_papers_from_scans_and_diagrams() {
        // Short pure-digital text-layer page (e.g. text-layer.pdf, 24 chars, 0 images): no OCR.
        assert!(!page_needs_ocr(
            "PDFcheckpoint provenance",
            false,
            0.0,
            false
        ));
        // Completely blank page: no OCR.
        assert!(!page_needs_ocr("   \n\t ", false, 0.0, false));
        // Vector-only page with 0 extractable text: OCR.
        assert!(page_needs_ocr("", false, 0.0, true));
        // Image-only scan (0 chars): OCR.
        assert!(page_needs_ocr("", true, 0.95, true));
        // Watermarked scan (23 chars < 80, even with tiled/small image): OCR.
        assert!(page_needs_ocr("Scanned by OfficeScan 1", true, 0.10, true));
        // Digital academic paper (>= 80 chars) with small logo/figure (< 25% area): NO OCR.
        let prose = "Attention Is All You Need introduces the Transformer architecture based solely on self-attention mechanisms.";
        assert!(prose.chars().count() >= OCR_MIN_TEXT_CHARS);
        assert!(!page_needs_ocr(prose, true, 0.12, true));
        assert!(!page_needs_ocr(prose, true, 0.249, true));
        // Mixed digital page (>= 80 chars) with large raster diagram (>= 25% area): OCR.
        assert!(page_needs_ocr(prose, true, 0.25, true));
        assert!(page_needs_ocr(prose, true, 0.42, true));
    }

    #[test]
    fn ocr_decision_never_flips_back_as_objects_accumulate() {
        // A scan only ever adds facts: flags turn on, the ratio grows.
        let steps = [
            (false, 0.0, false),
            (false, 0.0, true),
            (true, 0.1, true),
            (true, OCR_IMAGE_AREA_RATIO, true),
            (true, 0.9, true),
        ];
        for chars in [0, 1, OCR_MIN_TEXT_CHARS - 1, OCR_MIN_TEXT_CHARS, 500] {
            let verdicts: Vec<bool> = steps
                .iter()
                .map(|&(img, ratio, non)| {
                    PageObjectStats {
                        has_images: img,
                        max_image_area_ratio: ratio,
                        has_non_text_objects: non,
                    }
                    .needs_ocr(chars)
                })
                .collect();
            assert!(
                verdicts.windows(2).all(|w| !w[0] || w[1]),
                "chars={chars}: {verdicts:?}"
            );
            // The raw-text wrapper agrees with the counted form.
            let text = " ".repeat(3) + &"x".repeat(chars);
            for &(img, ratio, non) in &steps {
                assert_eq!(
                    page_needs_ocr(&text, img, ratio, non),
                    PageObjectStats {
                        has_images: img,
                        max_image_area_ratio: ratio,
                        has_non_text_objects: non,
                    }
                    .needs_ocr(chars)
                );
            }
        }
    }

    #[test]
    fn ocr_scan_settles_on_the_first_deciding_object() {
        let mut stats = PageObjectStats::default();
        // No text: the first non-text object decides.
        assert!(!stats.needs_ocr(0));
        stats.has_non_text_objects = true;
        assert!(stats.needs_ocr(0));
        // Short text: a non-image object does not decide, the first image does.
        assert!(!stats.needs_ocr(5));
        stats.has_images = true;
        assert!(stats.needs_ocr(5));
        // Long text: a small image does not decide, a large one does.
        stats.max_image_area_ratio = OCR_IMAGE_AREA_RATIO - 0.01;
        assert!(!stats.needs_ocr(OCR_MIN_TEXT_CHARS));
        stats.max_image_area_ratio = OCR_IMAGE_AREA_RATIO;
        assert!(stats.needs_ocr(OCR_MIN_TEXT_CHARS));
    }

    #[test]
    fn pdf_object_load_error_stops_inspection_with_an_error() {
        let objects = [
            Ok(1),
            Err(PdfiumError::PdfiumLibraryInternalError(
                PdfiumInternalError::PageError,
            )),
            Ok(2),
        ];
        let mut visited = Vec::new();
        let err = visit_objects(objects.into_iter(), |object| {
            visited.push(*object);
            Ok(VisitOutcome::Continue)
        })
        .unwrap_err();
        assert_eq!(visited, [1]);
        assert!(
            err.to_string().contains("loading PDF page object"),
            "{err:#}"
        );
    }

    #[test]
    fn pdf_page_lookup_error_is_reported() {
        let Some(pdfium) = pdfium() else { return };
        let bytes = multi_page_pdf(2);
        let doc = pdfium.load_pdf_from_byte_slice(&bytes, None).unwrap();
        load_pdf_page(doc.pages(), 1).unwrap();
        let err = load_pdf_page(doc.pages(), 2).err().unwrap();
        assert!(err.to_string().contains("loading PDF page 3"), "{err:#}");
    }

    #[test]
    fn invalid_pdf_page_area_cannot_skip_ocr_checks_and_be_indexed() {
        assert!(checked_page_area(f32::NAN, 72.0).is_err());
        assert!(checked_page_area(f32::INFINITY, 72.0).is_err());
        assert!(checked_page_area(0.0, 72.0).is_err());
        assert_eq!(checked_page_area(72.0, 144.0).unwrap(), 10_368.0);
    }

    fn clean_tempdir() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = if cfg!(target_os = "macos") {
            fs::canonicalize(dir.path()).unwrap()
        } else {
            dir.path().to_path_buf()
        };
        (dir, path)
    }

    fn create_dir_link(target: &Path, link: &Path) {
        #[cfg(windows)]
        {
            let out = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .expect("create windows directory junction");
            assert!(
                out.status.success(),
                "mklink /J failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).expect("create unix symlink");
        }
    }

    fn try_create_file_link(target: &Path, link: &Path) -> bool {
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).is_ok()
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn discovery_candidates_respect_priority_order_and_venv_layouts() {
        let (_dir, base) = clean_tempdir();
        let state = base.join("state");
        let repo = base.join("repo");
        let py_unix = repo
            .join(".venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&py_unix).unwrap();
        let exe = repo.join("target").join("release").join("footnote");
        let lib = OsStr::new("libpdfium.so");

        let candidates = discovery_candidates(Some(&state), Some(&exe), None, lib);
        assert_eq!(
            candidates[0],
            state.join("plugins").join("pdfium").join("libpdfium.so"),
            "state/plugins/pdfium must come first"
        );
        assert_eq!(
            candidates[1],
            state.join("modules").join("pdfium").join("libpdfium.so"),
            "state/modules/pdfium must come before .venv"
        );
        assert!(
            candidates.contains(&py_unix.join("libpdfium.so")),
            "must discover Unix .venv/lib/python3.X/site-packages/pypdfium2_raw"
        );
        assert!(
            candidates.contains(
                &repo
                    .join(".venv")
                    .join("Lib")
                    .join("site-packages")
                    .join("pypdfium2_raw")
                    .join("libpdfium.so")
            ),
            "must include Windows .venv/Lib/site-packages/pypdfium2_raw layout"
        );
    }

    #[test]
    fn discovery_candidates_excludes_cwd_and_ancestor_venvs() {
        let (_dir, base) = clean_tempdir();
        let state = base.join("state");
        let install_dir = base.join("install");
        let exe = install_dir.join("footnote");
        let untrusted_repo = base.join("untrusted_repo");
        fs::create_dir_all(untrusted_repo.join(".git")).unwrap();

        let nested_cwd = untrusted_repo.join("sub").join("work");
        for root in [&untrusted_repo, &nested_cwd] {
            let win_raw = root
                .join(".venv")
                .join("Lib")
                .join("site-packages")
                .join("pypdfium2_raw");
            let unix_raw = root
                .join(".venv")
                .join("lib")
                .join("python3.12")
                .join("site-packages")
                .join("pypdfium2_raw");
            fs::create_dir_all(&win_raw).unwrap();
            fs::create_dir_all(&unix_raw).unwrap();
            for lib_name in ["pdfium.dll", "libpdfium.so"] {
                fs::write(win_raw.join(lib_name), b"untrusted").unwrap();
                fs::write(unix_raw.join(lib_name), b"untrusted").unwrap();
            }
        }

        let cwd = std::env::current_dir().unwrap();
        let cwd_repo = cwd.ancestors().find(|a| a.join(".git").exists());

        for lib_name in ["pdfium.dll", "libpdfium.so"] {
            let lib = OsStr::new(lib_name);
            let candidates = discovery_candidates(Some(&state), Some(&exe), None, lib);
            assert!(
                candidates
                    .iter()
                    .all(|p| p.starts_with(&state) || p.starts_with(&install_dir)),
                "unexpected candidate outside trusted state/exe dirs for {lib_name}: {candidates:?}"
            );
            assert!(
                candidates.iter().all(|p| !p.starts_with(&untrusted_repo)),
                "untrusted cwd/ancestor candidates must not be returned for {lib_name}: {candidates:?}"
            );
            assert!(
                candidates.iter().all(|p| !p.starts_with(&cwd)),
                "process cwd must never appear in candidates for {lib_name}: {candidates:?}"
            );
            if let Some(repo_root) = cwd_repo {
                assert!(
                    candidates.iter().all(|p| !p.starts_with(repo_root)),
                    "process cwd repo ancestor must never appear in candidates: {candidates:?}"
                );
            }
            assert!(
                discovery_candidates(None, None, Some(Path::new("bin/python")), lib).is_empty(),
                "relative 2-component bin/python must not produce cwd-relative candidates"
            );
            assert!(
                discovery_candidates(None, None, Some(Path::new("Scripts/python.exe")), lib)
                    .is_empty(),
                "relative 2-component Scripts/python.exe must not produce cwd-relative candidates"
            );
        }
    }

    #[test]
    fn discovery_candidates_rejects_symlinked_intermediate_dirs_and_keeps_trusted_roots() {
        let (_dir, base) = clean_tempdir();
        let lib = OsStr::new("libpdfium.so");

        let outside = base.join("outside");
        let outside_win_raw = outside
            .join("Lib")
            .join("site-packages")
            .join("pypdfium2_raw");
        let outside_unix_raw = outside
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&outside_win_raw).unwrap();
        fs::create_dir_all(&outside_unix_raw).unwrap();
        fs::write(outside_win_raw.join(lib), b"outside").unwrap();
        fs::write(outside_unix_raw.join(lib), b"outside").unwrap();
        fs::write(outside.join(lib), b"outside").unwrap();

        // Case A: symlinked .venv directory under exe's checkout root.
        let repo_a = base.join("repo_symlink_venv");
        fs::create_dir_all(repo_a.join("target").join("release")).unwrap();
        create_dir_link(&outside, &repo_a.join(".venv"));
        let exe_a = repo_a.join("target").join("release").join("footnote");
        let candidates_a = discovery_candidates(None, Some(&exe_a), None, lib);
        assert!(
            !candidates_a
                .iter()
                .any(|p| p.starts_with(repo_a.join(".venv"))),
            "symlinked .venv must be rejected: {candidates_a:?}"
        );

        create_dir_link(&outside, &exe_a.parent().unwrap().join(".venv"));
        assert!(
            extract::python_path_for(&exe_a).is_err(),
            "Python discovery must reject linked venvs without trying a bare interpreter directory"
        );

        // Case B: symlinked pypdfium2_raw directory inside real .venv.
        let repo_b = base.join("repo_symlink_raw");
        let site_b = repo_b.join(".venv").join("Lib").join("site-packages");
        fs::create_dir_all(&site_b).unwrap();
        create_dir_link(&outside_win_raw, &site_b.join("pypdfium2_raw"));
        let exe_b = repo_b.join("footnote");
        let candidates_b = discovery_candidates(None, Some(&exe_b), None, lib);
        assert!(
            !candidates_b
                .iter()
                .any(|p| p.starts_with(site_b.join("pypdfium2_raw"))),
            "symlinked pypdfium2_raw must be rejected: {candidates_b:?}"
        );

        // Case C: symlinked <state>/plugins/pdfium and <state>/modules/pdfium directories.
        let bad_state = base.join("bad_state");
        fs::create_dir_all(bad_state.join("plugins")).unwrap();
        fs::create_dir_all(bad_state.join("modules")).unwrap();
        create_dir_link(&outside, &bad_state.join("plugins").join("pdfium"));
        create_dir_link(&outside, &bad_state.join("modules").join("pdfium"));
        let candidates_c = discovery_candidates(Some(&bad_state), None, None, lib);
        assert!(
            candidates_c.is_empty(),
            "symlinked state/plugins/pdfium and state/modules/pdfium must be rejected: {candidates_c:?}"
        );

        // Case D: real trusted roots keep expected priority order (including Unix-style symlinked bin/python).
        let good_state = base.join("good_state");
        fs::create_dir_all(good_state.join("plugins").join("pdfium")).unwrap();
        fs::create_dir_all(good_state.join("modules").join("pdfium")).unwrap();

        let py_venv = base.join("py_venv");
        let py_raw = py_venv
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&py_raw).unwrap();
        let py_exe = if cfg!(windows) {
            py_venv.join("Scripts").join("python.exe")
        } else {
            py_venv.join("bin").join("python")
        };
        if let Some(py_bin_dir) = py_exe.parent() {
            fs::create_dir_all(py_bin_dir).unwrap();
            let real_py = base.join("system_python");
            fs::write(&real_py, b"").unwrap();
            let _ = try_create_file_link(&real_py, &py_exe);
        }

        let good_repo = base.join("good_repo");
        let deps_dir = good_repo.join("target").join("debug").join("deps");
        fs::create_dir_all(&deps_dir).unwrap();
        let exe_d = deps_dir.join("footnote-test");
        let exe_dir_raw = deps_dir
            .join(".venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&exe_dir_raw).unwrap();
        let repo_raw = good_repo
            .join(".venv")
            .join("lib")
            .join("python3.12")
            .join("site-packages")
            .join("pypdfium2_raw");
        fs::create_dir_all(&repo_raw).unwrap();

        let candidates_d =
            discovery_candidates(Some(&good_state), Some(&exe_d), Some(&py_exe), lib);
        let expected_plugin = good_state.join("plugins").join("pdfium").join(lib);
        let expected_state = good_state.join("modules").join("pdfium").join(lib);
        let expected_py = py_raw.join(lib);
        let expected_exe_dir = exe_dir_raw.join(lib);
        let expected_repo = repo_raw.join(lib);

        let pos = |target: &Path| {
            candidates_d
                .iter()
                .position(|p| p == target)
                .unwrap_or_else(|| {
                    panic!(
                        "missing trusted candidate {}: {candidates_d:?}",
                        target.display()
                    )
                })
        };
        let plugin_idx = pos(&expected_plugin);
        let state_idx = pos(&expected_state);
        let py_idx = pos(&expected_py);
        let exe_dir_idx = pos(&expected_exe_dir);
        let repo_idx = pos(&expected_repo);
        assert!(plugin_idx < state_idx);
        assert!(state_idx < py_idx);
        assert!(py_idx < exe_dir_idx);
        assert!(exe_dir_idx < repo_idx);
    }

    #[test]
    fn verify_plugin_pdfium_checks_receipt_hash_policy_and_links() {
        let (_dir, base) = clean_tempdir();
        let state = base.join("state");
        let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
        fs::create_dir_all(&plugin_dir).unwrap();

        let lib_name = Pdfium::pdfium_platform_library_name();
        let lib_path = plugin_dir.join(&lib_name);
        let payload = b"fake-pdfium-binary";
        fs::write(&lib_path, payload).unwrap();
        let sha256 = footnote_core::hash(payload);

        let write_receipt = |id: &str, version: &str, abi: u32, platform: &str, hash: &str| {
            let receipt = serde_json::json!({
                "id": id,
                "name": "PDFium",
                "platform": platform,
                "version": version,
                "abi_version": abi,
                "sha256": hash,
                "size_bytes": payload.len(),
                "source": "https://example.com",
                "path": lib_path,
                "installed_at": 1,
                "verified_at": 1,
            });
            fs::write(
                plugin_dir.join("installed.json"),
                serde_json::to_vec(&receipt).unwrap(),
            )
            .unwrap();
        };

        let missing_policy = Some(base.join("missing-policy.json"));
        let platform = footnote_search::device::current_platform();
        let engine = env!("CARGO_PKG_VERSION");

        // Missing receipt must fail.
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Valid receipt + matching hash must pass.
        write_receipt(
            PDFIUM_PLUGIN_ID,
            engine,
            PDFIUM_ABI_VERSION,
            platform,
            &sha256,
        );
        assert!(
            verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_ok(),
            "valid pdfium plugin install must verify"
        );

        // Wrong SHA-256 must fail.
        write_receipt(
            PDFIUM_PLUGIN_ID,
            engine,
            PDFIUM_ABI_VERSION,
            platform,
            &"0".repeat(64),
        );
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Wrong engine version, ABI, platform, or id must fail.
        write_receipt(
            PDFIUM_PLUGIN_ID,
            "0.0.0",
            PDFIUM_ABI_VERSION,
            platform,
            &sha256,
        );
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
        write_receipt(
            PDFIUM_PLUGIN_ID,
            engine,
            PDFIUM_ABI_VERSION + 1,
            platform,
            &sha256,
        );
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
        write_receipt(
            PDFIUM_PLUGIN_ID,
            engine,
            PDFIUM_ABI_VERSION,
            "other-arch",
            &sha256,
        );
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());
        write_receipt(
            "other-plugin",
            engine,
            PDFIUM_ABI_VERSION,
            platform,
            &sha256,
        );
        assert!(verify_plugin_pdfium_at(&state, &lib_path, missing_policy.clone()).is_err());

        // Policy forbid must fail even when receipt and hash match.
        write_receipt(
            PDFIUM_PLUGIN_ID,
            engine,
            PDFIUM_ABI_VERSION,
            platform,
            &sha256,
        );
        let policy_path = base.join("policy.json");
        fs::write(
            &policy_path,
            r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "no pdfium"}}}"#,
        )
        .unwrap();
        let err = verify_plugin_pdfium_at(&state, &lib_path, Some(policy_path)).unwrap_err();
        assert!(err.contains("no pdfium"), "{err}");

        // Symlinked library leaf must fail when symlinks are permitted.
        let outside = base.join("outside.bin");
        fs::write(&outside, payload).unwrap();
        let linked_lib = plugin_dir.join("linked_pdfium.bin");
        if try_create_file_link(&outside, &linked_lib) {
            assert!(verify_plugin_pdfium_at(&state, &linked_lib, missing_policy).is_err());
        }
    }

    #[test]
    fn verify_plugin_pdfium_cached_hits_once_and_rechecks_receipt_and_policy() {
        let dir = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(dir.path()).unwrap();
        let state = base.join("state");
        let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
        fs::create_dir_all(&plugin_dir).unwrap();
        let lib_path = plugin_dir.join("fake_pdfium.bin");
        let payload = b"cached-pdfium-test-bytes";
        fs::write(&lib_path, payload).unwrap();
        let sha256 = footnote_core::hash(payload);
        let receipt_path = plugin_dir.join("installed.json");
        let write_receipt = |hash: &str| {
            let receipt = serde_json::json!({
                "id": PDFIUM_PLUGIN_ID,
                "version": env!("CARGO_PKG_VERSION"),
                "abi_version": PDFIUM_ABI_VERSION,
                "platform": footnote_search::device::current_platform(),
                "sha256": hash,
                "installed_at": "2026-11-01T00:00:00Z",
            });
            fs::write(&receipt_path, serde_json::to_vec(&receipt).unwrap()).unwrap();
        };
        let missing_policy = Some(base.join("missing-policy.json"));
        write_receipt(&sha256);

        let misses_before = pdfium_verify_cache_misses();
        assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_ok());
        assert_eq!(pdfium_verify_cache_misses(), misses_before + 1);
        // Second call with identical file + receipt must hit the cache.
        assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_ok());
        assert_eq!(pdfium_verify_cache_misses(), misses_before + 1);
        // Overwriting receipt with wrong hash (same length) must miss and fail.
        write_receipt(&"0".repeat(64));
        assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, missing_policy.clone()).is_err());
        assert_eq!(pdfium_verify_cache_misses(), misses_before + 2);
        // Adding a forbid policy must fail closed even when receipt & hash match again.
        write_receipt(&sha256);
        let policy_path = base.join("policy.json");
        fs::write(
            &policy_path,
            r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "blocked"}}}"#,
        )
        .unwrap();
        assert!(verify_plugin_pdfium_cached_at(&state, &lib_path, Some(policy_path)).is_err());
    }

    #[test]
    fn forbid_policy_fails_closed_without_falling_through_to_venv_or_system() {
        let (_dir, base) = clean_tempdir();
        let state = base.join("state");
        let lib_name = Pdfium::pdfium_platform_library_name();
        let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
        let module_dir = state.join("modules").join("pdfium");
        fs::create_dir_all(&plugin_dir).unwrap();
        fs::create_dir_all(&module_dir).unwrap();
        fs::write(plugin_dir.join(&lib_name), b"plugin").unwrap();
        fs::write(module_dir.join(&lib_name), b"module").unwrap();

        let policy_path = base.join("policy.json");
        fs::write(
            &policy_path,
            r#"{"plugins": {"pdfium": {"action": "forbid", "reason": "pdfium banned"}}}"#,
        )
        .unwrap();

        let mut bind_called = false;
        let mut system_called = false;
        let res = load_pdfium_with(
            Some(policy_path.clone()),
            None,
            Some(&state),
            None,
            None,
            lib_name.as_os_str(),
            true,
            |_| {
                bind_called = true;
                Some(())
            },
            || {
                system_called = true;
                Some(())
            },
        );
        assert!(res.is_none());
        assert!(
            !bind_called,
            "must not fall through to modules/venv on Forbid"
        );
        assert!(
            !system_called,
            "must not fall through to system pdfium on Forbid"
        );

        // FOOTNOTE_PDFIUM_PATH must also fail closed under Forbid policy.
        let custom = base.join(&lib_name);
        fs::write(&custom, b"custom").unwrap();
        let err = resolve_pdfium_override_at(
            Some(&state),
            custom.as_os_str(),
            lib_name.as_os_str(),
            Some(policy_path),
            true,
        )
        .unwrap_err();
        assert!(err.contains("pdfium banned"), "{err}");
    }

    #[test]
    fn pdfium_override_requires_receipt_in_release_mode_and_enforces_no_links() {
        let (_dir, base) = clean_tempdir();
        let state = base.join("state");
        let lib_name = Pdfium::pdfium_platform_library_name();
        let plugin_dir = state.join("plugins").join(PDFIUM_PLUGIN_ID);
        fs::create_dir_all(&plugin_dir).unwrap();
        let lib_path = plugin_dir.join(&lib_name);
        let payload = b"verified-pdfium";
        fs::write(&lib_path, payload).unwrap();
        let missing_policy = Some(base.join("missing-policy.json"));

        // Release mode (`allow_unverified_override = false`) rejects unverified override.
        assert!(
            resolve_pdfium_override_at(
                Some(&state),
                lib_path.as_os_str(),
                lib_name.as_os_str(),
                missing_policy.clone(),
                false,
            )
            .is_err()
        );

        // With a valid receipt matching SHA-256, release mode accepts it.
        let receipt = serde_json::json!({
            "id": PDFIUM_PLUGIN_ID,
            "version": env!("CARGO_PKG_VERSION"),
            "abi_version": PDFIUM_ABI_VERSION,
            "platform": footnote_core::plugin_verify::current_platform(),
            "sha256": footnote_core::hash(payload),
        });
        fs::write(
            plugin_dir.join("installed.json"),
            serde_json::to_vec(&receipt).unwrap(),
        )
        .unwrap();
        assert_eq!(
            resolve_pdfium_override_at(
                Some(&state),
                lib_path.as_os_str(),
                lib_name.as_os_str(),
                missing_policy.clone(),
                false,
            )
            .unwrap(),
            Some(lib_path.clone())
        );

        // Empty override disables native PDFium.
        assert_eq!(
            resolve_pdfium_override_at(
                Some(&state),
                OsStr::new(""),
                lib_name.as_os_str(),
                missing_policy,
                false,
            )
            .unwrap(),
            None
        );
    }

    #[test]
    fn is_safe_library_path_rejects_symlinked_segments_and_accepts_trusted_files() {
        let (_dir, base) = clean_tempdir();
        let lib_name = OsStr::new("pdfium.dll");

        let trusted_dir = base.join("trusted");
        fs::create_dir_all(&trusted_dir).unwrap();
        let real_file = trusted_dir.join(lib_name);
        fs::write(&real_file, b"trusted").unwrap();
        assert!(is_safe_library_path(&real_file));
        assert!(is_safe_library_path(&resolve_override_path(
            &trusted_dir,
            lib_name
        )));

        let outside = base.join("outside");
        let outside_raw = outside.join("pypdfium2_raw");
        fs::create_dir_all(&outside_raw).unwrap();
        fs::write(outside_raw.join(lib_name), b"outside").unwrap();

        // Symlinked pypdfium2_raw directory.
        let venv_site = base.join("venv1").join("Lib").join("site-packages");
        fs::create_dir_all(&venv_site).unwrap();
        create_dir_link(&outside_raw, &venv_site.join("pypdfium2_raw"));
        assert!(!is_safe_library_path(
            &venv_site.join("pypdfium2_raw").join(lib_name)
        ));

        // Symlinked .venv directory.
        let repo2 = base.join("repo2");
        fs::create_dir_all(&repo2).unwrap();
        create_dir_link(&outside, &repo2.join(".venv"));
        assert!(!is_safe_library_path(
            &repo2.join(".venv").join("pypdfium2_raw").join(lib_name)
        ));

        // Symlinked directory passed as FOOTNOTE_PDFIUM_PATH override.
        let override_link = base.join("override_link");
        create_dir_link(&outside_raw, &override_link);
        let resolved = resolve_override_path(&override_link, lib_name);
        assert!(!is_safe_library_path(&resolved));

        // Symlinked leaf file (always tested on Unix; tested on Windows when permitted).
        let leaf_link = trusted_dir.join("linked_pdfium.dll");
        if try_create_file_link(&real_file, &leaf_link) {
            assert!(!is_safe_library_path(&leaf_link));
        }

        // Directory and missing paths must not pass.
        assert!(!is_safe_library_path(&trusted_dir));
        assert!(!is_safe_library_path(
            &base.join("missing").join("pdfium.dll")
        ));
    }

    #[test]
    fn rotated_page_and_form_xobject_text_extracts_completely() {
        if !is_available() {
            return;
        }
        let pdf = rotated_form_xobject_pdf();
        let PdfOutcome::Extracted(ex) = try_extract_pdf(&pdf).expect("rotated PDF must extract")
        else {
            panic!("expected native extraction for rotated digital PDF");
        };
        assert_eq!(ex.status, "indexed");
        assert_eq!(ex.extractor, format!("{PDF_EXTRACTOR};chunker-v2"));
        assert_eq!(ex.pages.len(), 1);
        assert!(
            ex.pages[0].text.contains("Main page body text"),
            "missing main body text on /Rotate 90 page: {:?}",
            ex.pages[0].text
        );
        assert!(
            ex.pages[0].text.contains("Form XObject stamped text"),
            "missing Form XObject text on /Rotate 90 page: {:?}",
            ex.pages[0].text
        );
        assert!(!ex.pages[0].text.contains('\r'));
    }

    #[test]
    fn french_diacritics_extract_without_replacement_chars() {
        if !is_available() {
            return;
        }
        let pdf = french_winansi_pdf();
        let PdfOutcome::Extracted(ex) = try_extract_pdf(&pdf).expect("French PDF must extract")
        else {
            panic!("expected native extraction for French digital PDF");
        };
        let text = &ex.pages[0].text;
        assert!(!text.contains('\u{FFFD}'), "unexpected U+FFFD in {text:?}");
        for expected in [
            "Café", "résumé", "naïve", "façade", "cœur", "État", "Çà", "Œuvre",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text:?}");
        }
    }

    #[test]
    fn malformed_and_over_limit_pdfs_fail_closed_without_panics() {
        if !is_available() {
            return;
        }
        let err = try_extract_pdf(b"%PDF-1.4\ntruncated garbage").unwrap_err();
        assert!(
            err.to_string().contains("FormatError") || err.to_string().contains("PDFium"),
            "unexpected error: {err}"
        );

        let too_many_pages = multi_page_pdf(MAX_PAGES + 1);
        let err = try_extract_pdf(&too_many_pages).unwrap_err();
        assert!(
            err.to_string().contains("page limit"),
            "unexpected page-limit error: {err}"
        );

        let encrypted = encrypted_password_pdf();
        let err = try_extract_pdf(&encrypted).unwrap_err();
        assert!(
            err.to_string().contains("PasswordError") || err.to_string().contains("encrypted"),
            "unexpected encrypted error: {err}"
        );
    }

    fn encrypted_password_pdf() -> Vec<u8> {
        let content = b"BT /F1 12 Tf 72 720 Td (Secret text) Tj ET\n";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", content.len()).into_bytes();
        obj5.extend_from_slice(content);
        obj5.extend_from_slice(b"endstream");

        let objects = [
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5,
            b"<< /Filter /Standard /V 1 /R 2 /O (01234567890123456789012345678901) /U (01234567890123456789012345678901) /P -44 >>".to_vec(),
        ];
        let mut out = b"%PDF-1.4\n".to_vec();
        let mut offsets = vec![0usize];
        for (idx, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n", idx + 1).as_bytes());
            out.extend_from_slice(body);
            out.extend_from_slice(b"\nendobj\n");
        }
        let xref_pos = out.len();
        out.extend_from_slice(
            format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes(),
        );
        for off in offsets.iter().skip(1) {
            out.extend_from_slice(format!("{off:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(
            format!(
                "trailer\n<< /Size {} /Root 1 0 R /Encrypt 6 0 R /ID [<0011223344556677> <0011223344556677>] >>\nstartxref\n{xref_pos}\n%%EOF\n",
                objects.len() + 1
            )
            .as_bytes(),
        );
        out
    }

    #[test]
    fn image_coverage_and_text_density_control_ocr_escalation() {
        if !is_available() {
            return;
        }
        let long_prose = "This digital academic document contains ample selectable text exceeding eighty characters on the page plus a small decorative logo.";
        assert!(long_prose.chars().count() >= OCR_MIN_TEXT_CHARS);

        // Small logo: 100x100 = 10,000 / 484,704 (~2.1% < 25%) with >= 80 chars -> native!
        let small_logo_pdf = pdf_with_text_and_image(long_prose, 100, 100);
        match try_extract_pdf(&small_logo_pdf).unwrap() {
            PdfOutcome::Extracted(ex) => {
                assert!(ex.pages[0].text.contains("decorative logo"));
            }
            other => panic!("expected native extraction for small logo, got {other:?}"),
        }

        // Large diagram: 400x400 = 160,000 / 484,704 (~33% >= 25%) -> NeedsOcr!
        let large_diagram_pdf = pdf_with_text_and_image(long_prose, 400, 400);
        assert!(matches!(
            try_extract_pdf(&large_diagram_pdf).unwrap(),
            PdfOutcome::NeedsOcr
        ));

        // 23-char watermarked scan with image -> NeedsOcr!
        let watermark_scan_pdf = pdf_with_text_and_image("Scanned watermark 2026!", 100, 100);
        assert!(matches!(
            try_extract_pdf(&watermark_scan_pdf).unwrap(),
            PdfOutcome::NeedsOcr
        ));
    }

    #[test]
    fn form_xobject_dag_aborts_within_visit_budget() {
        if !is_available() {
            return;
        }
        // Build a 15-level Form XObject DAG where each level invokes 4 copies of the next level
        // (4^15 = 1.07B paths through ~18 objects).
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(), // 1
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(), // 2
            // Page (3) references Font (4), Contents (5), and top Form XObject /F0 (6).
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(), // 4
        ];
        let page_stream = b"/F0 Do\n";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        obj5.extend_from_slice(page_stream);
        obj5.extend_from_slice(b"endstream");
        objects.push(obj5); // 5

        let levels = 15usize;
        for level in 0..levels {
            let next_obj_num = 6 + level + 1;
            let body = if level + 1 < levels {
                b"/Sub Do /Sub Do /Sub Do /Sub Do\n".to_vec()
            } else {
                b"BT /F1 12 Tf 72 720 Td (Leaf DAG text) Tj ET\n".to_vec()
            };
            let resources = if level + 1 < levels {
                format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
            } else {
                "<< /Font << /F1 4 0 R >> >>".to_string()
            };
            let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
            form.extend_from_slice(&body);
            form.extend_from_slice(b"endstream");
            objects.push(form);
        }

        let pdf = build_pdf(&objects);
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let res = try_extract_pdf(&pdf).map(|_| ());
            let _ = tx.send(res);
        });
        let outcome = rx
            .recv_timeout(std::time::Duration::from_secs(3))
            .expect("Form XObject DAG must abort within visit budget without hanging");
        let err = outcome.expect_err("Form XObject DAG must be rejected before PDFium hangs");
        assert!(
            format!("{err:#}").contains("visit budget"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn form_xobject_precheck_accepts_benign_form_xobject() {
        let form_stream = b"BT /F1 12 Tf 72 720 Td (Stamp) Tj ET\n";
        let mut form_obj = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /Font << /F1 4 0 R >> >> /Length {} >>\nstream\n",
            form_stream.len()
        )
        .into_bytes();
        form_obj.extend_from_slice(form_stream);
        form_obj.extend_from_slice(b"endstream");
        let page_stream = b"/F0 Do\n";
        let mut contents_obj =
            format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        contents_obj.extend_from_slice(page_stream);
        contents_obj.extend_from_slice(b"endstream");
        let objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents_obj,
            form_obj,
        ];
        let pdf = build_pdf(&objects);
        assert!(check_form_xobject_expansion_budget(&pdf).is_ok());
    }

    #[test]
    fn form_xobject_precheck_rejects_exponential_dag_and_cycle() {
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        let page_stream = b"/F0 Do\n";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        obj5.extend_from_slice(page_stream);
        obj5.extend_from_slice(b"endstream");
        objects.push(obj5);
        let levels = 15usize;
        for level in 0..levels {
            let next_obj_num = 6 + level + 1;
            let body = if level + 1 < levels {
                b"/Sub Do /Sub Do /Sub Do /Sub Do\n".to_vec()
            } else {
                b"BT /F1 12 Tf 72 720 Td (Leaf DAG text) Tj ET\n".to_vec()
            };
            let resources = if level + 1 < levels {
                format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
            } else {
                "<< /Font << /F1 4 0 R >> >>".to_string()
            };
            let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
            form.extend_from_slice(&body);
            form.extend_from_slice(b"endstream");
            objects.push(form);
        }
        let dag_pdf = build_pdf(&objects);
        let dag_err = check_form_xobject_expansion_budget(&dag_pdf).unwrap_err();
        assert!(
            format!("{dag_err:#}").contains("visit budget"),
            "{dag_err:#}"
        );

        let cycle_body = b"/Sub Do\n";
        let mut cycle_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            cycle_body.len()
        )
        .into_bytes();
        cycle_form.extend_from_slice(cycle_body);
        cycle_form.extend_from_slice(b"endstream");
        let cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            {
                let mut c = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
                c.extend_from_slice(page_stream);
                c.extend_from_slice(b"endstream");
                c
            },
            cycle_form,
        ]);
        let cycle_err = check_form_xobject_expansion_budget(&cycle_pdf).unwrap_err();
        assert!(
            format!("{cycle_err:#}").contains("visit budget"),
            "{cycle_err:#}"
        );
    }

    #[test]
    fn visit_budget_caps_exponential_dag_traversal() {
        fn walk_dag(depth: usize, remaining: &mut usize, visited: &mut usize) {
            if !consume_page_object_visit(remaining) {
                return;
            }
            *visited += 1;
            if depth >= MAX_FORM_DEPTH {
                return;
            }
            for _ in 0..4 {
                walk_dag(depth + 1, remaining, visited);
            }
        }
        let mut remaining = MAX_PAGE_OBJECT_VISITS;
        let mut visited = 0usize;
        walk_dag(0, &mut remaining, &mut visited);
        assert_eq!(visited, MAX_PAGE_OBJECT_VISITS);
        assert_eq!(remaining, 0);
    }

    #[test]
    fn scan_indirect_objects_handles_20k_tiny_non_stream_objects_with_1mib_tail_fast() {
        let mut pdf = Vec::with_capacity(20_000 * 20 + 1_048_576);
        pdf.extend_from_slice(b"%PDF-1.4\n");
        for n in 1..=20_000u32 {
            pdf.extend_from_slice(format!("{n} 0 obj<<>>endobj\n").as_bytes());
        }
        pdf.extend(std::iter::repeat_n(b'%', 1_048_576));

        let t0 = std::time::Instant::now();
        let objects = scan_indirect_objects(&pdf);
        let elapsed = t0.elapsed();
        assert_eq!(objects.len(), 20_000);
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "scan_indirect_objects took {elapsed:?} on 20k tiny objects + 1 MiB tail"
        );
    }

    #[test]
    fn visit_objects_stops_immediately_when_remaining_visits_reaches_zero() {
        // Case 1: starting with remaining_visits == 0 halts on first item without pulling the rest.
        let mut fetched = 0usize;
        let mut remaining = 0usize;
        let outcome = visit_objects(
            (0..500).map(|i| {
                fetched += 1;
                Ok::<usize, PdfiumError>(i)
            }),
            |_| {
                if !consume_page_object_visit(&mut remaining) {
                    return Ok(VisitOutcome::BudgetExceeded);
                }
                Ok(VisitOutcome::Continue)
            },
        )
        .unwrap();
        assert_eq!(outcome, VisitOutcome::BudgetExceeded);
        assert!(outcome.escalates_to_ocr());
        assert_eq!(remaining, 0);
        assert_eq!(
            fetched, 1,
            "must halt immediately without further iterator/FFI calls"
        );

        // Case 2: exhausting mid-iteration halts immediately on the first over-budget item.
        let mut fetched = 0usize;
        let mut remaining = 3usize;
        let outcome = visit_objects(
            (0..500).map(|i| {
                fetched += 1;
                Ok::<usize, PdfiumError>(i)
            }),
            |_| {
                if !consume_page_object_visit(&mut remaining) {
                    return Ok(VisitOutcome::BudgetExceeded);
                }
                Ok(VisitOutcome::Continue)
            },
        )
        .unwrap();
        assert_eq!(outcome, VisitOutcome::BudgetExceeded);
        assert!(outcome.escalates_to_ocr());
        assert_eq!(remaining, 0);
        assert_eq!(fetched, 4);
    }

    #[test]
    fn form_depth_cap_stops_traversal_and_escalates_to_ocr() {
        assert_eq!(
            check_form_depth_budget(MAX_FORM_DEPTH - 1),
            VisitOutcome::Continue
        );
        assert_eq!(
            check_form_depth_budget(MAX_FORM_DEPTH),
            VisitOutcome::BudgetExceeded
        );
        assert!(check_form_depth_budget(MAX_FORM_DEPTH).escalates_to_ocr());

        // Simulate nested XObjectForm traversal using visit_objects + check_form_depth_budget:
        // once depth == MAX_FORM_DEPTH is reached, remaining sibling objects must not be fetched.
        fn walk_nested(
            depth: usize,
            remaining: &mut usize,
            fetched: &std::cell::Cell<usize>,
        ) -> Result<VisitOutcome> {
            let siblings = (0..10).map(|idx| {
                fetched.set(fetched.get() + 1);
                Ok::<usize, PdfiumError>(idx)
            });
            visit_objects(siblings, |_| {
                if !consume_page_object_visit(remaining) {
                    return Ok(VisitOutcome::BudgetExceeded);
                }
                if check_form_depth_budget(depth) == VisitOutcome::BudgetExceeded {
                    return Ok(VisitOutcome::BudgetExceeded);
                }
                walk_nested(depth + 1, remaining, fetched)
            })
        }

        let mut remaining = MAX_PAGE_OBJECT_VISITS;
        let fetched = std::cell::Cell::new(0usize);
        let outcome = walk_nested(0, &mut remaining, &fetched).unwrap();
        assert_eq!(outcome, VisitOutcome::BudgetExceeded);
        assert!(outcome.escalates_to_ocr());
        // Only one child per level (0..=MAX_FORM_DEPTH) is fetched before immediate halt.
        assert_eq!(fetched.get(), MAX_FORM_DEPTH + 1);

        // End-to-end PDFium check when available: linear nested Form XObject chain of depth
        // MAX_FORM_DEPTH + 1 has plenty of text and no images, yet escalates to NeedsOcr.
        if !is_available() {
            return;
        }
        let long_text = "This digital document has ample selectable text exceeding eighty characters on the page while nesting Form XObjects past the recursion limit.";
        assert!(long_text.chars().count() >= OCR_MIN_TEXT_CHARS);
        let levels = MAX_FORM_DEPTH + 2;
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        let page_stream = format!("BT /F1 10 Tf 36 720 Td ({long_text}) Tj ET\n/F0 Do\n");
        let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        obj5.extend_from_slice(page_stream.as_bytes());
        obj5.extend_from_slice(b"endstream");
        objects.push(obj5);
        for level in 0..levels {
            let next_obj_num = 6 + level + 1;
            let body = if level + 1 < levels {
                b"/Sub Do\n".to_vec()
            } else {
                b"BT /F1 10 Tf 36 680 Td (Deep leaf) Tj ET\n".to_vec()
            };
            let resources = if level + 1 < levels {
                format!("<< /XObject << /Sub {next_obj_num} 0 R >> >>")
            } else {
                "<< /Font << /F1 4 0 R >> >>".to_string()
            };
            let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources {resources} /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
            form.extend_from_slice(&body);
            form.extend_from_slice(b"endstream");
            objects.push(form);
        }
        let pdf = build_pdf(&objects);
        assert!(matches!(
            try_extract_pdf(&pdf).unwrap(),
            PdfOutcome::NeedsOcr
        ));
    }

    fn zlib_compress(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn precheck_rejects_256kib_flate_truncation() {
        // Direct decode_stream_for_precheck check: payload inflating to >= 256 KiB fails closed.
        let mut padded = vec![b' '; usize::try_from(MAX_PRECHECK_INFLATE_BYTES).unwrap()];
        padded.extend_from_slice(b"/Sub Do /Sub Do /Sub Do /Sub Do\n");
        let compressed = zlib_compress(&padded);
        let err =
            decode_stream_for_precheck(b"<< /Filter /FlateDecode >>", &compressed).unwrap_err();
        assert!(
            format!("{err:#}").contains("inflation limit"),
            "unexpected error: {err:#}"
        );

        // Exact MAX_PRECHECK_INFLATE_BYTES also fails closed.
        let exact = vec![b' '; usize::try_from(MAX_PRECHECK_INFLATE_BYTES).unwrap()];
        assert!(
            decode_stream_for_precheck(b"<< /Filter /FlateDecode >>", &zlib_compress(&exact))
                .is_err()
        );

        // Full PDF check: a Form XObject hiding `/Sub Do` past 256 KiB padding fails closed.
        let mut form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter /FlateDecode /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            compressed.len()
        )
        .into_bytes();
        form.extend_from_slice(&compressed);
        form.extend_from_slice(b"\nendstream");
        let page_stream = b"/F0 Do\n";
        let mut contents = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        contents.extend_from_slice(page_stream);
        contents.extend_from_slice(b"endstream");
        let pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents,
            form,
        ]);
        let err = check_form_xobject_expansion_budget(&pdf).unwrap_err();
        assert!(
            format!("{err:#}").contains("inflation limit"),
            "unexpected PDF precheck error: {err:#}"
        );
    }

    #[test]
    fn precheck_hex_unescapes_filters_and_rejects_unsupported_or_chained_filters() {
        let plain = b"/Sub Do /Sub Do\n";
        let compressed = zlib_compress(plain);

        // Hex-escaped /Fl#61teDecode (single name and single-element array) decodes cleanly.
        assert_eq!(
            decode_stream_for_precheck(b"<< /Filter /Fl#61teDecode >>", &compressed).unwrap(),
            plain
        );
        assert_eq!(
            decode_stream_for_precheck(b"<< /F#69lter [/Fl#61teDecode] >>", &compressed).unwrap(),
            plain
        );

        // Unsupported single filters fail closed (including hex-escaped names and indirect refs).
        for header in [
            b"<< /Filter /ASCIIHexDecode >>".as_slice(),
            b"<< /Filter /ASCII85Decode >>".as_slice(),
            b"<< /Filter /LZWDecode >>".as_slice(),
            b"<< /Filter /ASCII#38#35Decode >>".as_slice(),
            b"<< /Filter [/ASCII85Decode] >>".as_slice(),
            b"<< /Filter 9 0 R >>".as_slice(),
        ] {
            assert!(
                decode_stream_for_precheck(header, plain).is_err(),
                "expected failure for header {}",
                String::from_utf8_lossy(header)
            );
        }

        // Chained filters fail closed even when every stage is /FlateDecode.
        let double_compressed = zlib_compress(&compressed);
        for header in [
            b"<< /Filter [/FlateDecode /FlateDecode] >>".as_slice(),
            b"<< /Filter [/Fl#61teDecode /FlateDecode] >>".as_slice(),
            b"<< /Filter [/FlateDecode /ASCII85Decode] >>".as_slice(),
        ] {
            let err = decode_stream_for_precheck(header, &double_compressed).unwrap_err();
            assert!(
                format!("{err:#}").contains("chained"),
                "expected chained-filter error for {}: {err:#}",
                String::from_utf8_lossy(header)
            );
        }

        // Full PDF precheck catches a Form XObject cycle compressed with /Fl#61teDecode.
        let cycle_compressed = zlib_compress(b"/Sub Do\n");
        let mut cycle_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter /Fl#61teDecode /Resources << /XObject << /Sub 6 0 R >> >> /Length {} >>\nstream\n",
            cycle_compressed.len()
        )
        .into_bytes();
        cycle_form.extend_from_slice(&cycle_compressed);
        cycle_form.extend_from_slice(b"\nendstream");
        let page_stream = b"/F0 Do\n";
        let mut contents = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        contents.extend_from_slice(page_stream);
        contents.extend_from_slice(b"endstream");
        let hex_cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents.clone(),
            cycle_form,
        ]);
        let err = check_form_xobject_expansion_budget(&hex_cycle_pdf).unwrap_err();
        assert!(format!("{err:#}").contains("visit budget"), "{err:#}");

        // Full PDF precheck rejects a Form XObject using chained filters.
        let mut chained_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Filter [/FlateDecode /FlateDecode] /Length {} >>\nstream\n",
            double_compressed.len()
        )
        .into_bytes();
        chained_form.extend_from_slice(&double_compressed);
        chained_form.extend_from_slice(b"\nendstream");
        let chained_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents.clone(),
            chained_form,
        ]);
        assert!(check_form_xobject_expansion_budget(&chained_pdf).is_err());

        // Benign JPEG Image XObject (/Subtype /Image /Filter /DCTDecode) must still be accepted.
        let jpeg_img = b"<< /Type /XObject /Subtype /Image /Width 1 /Height 1 /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode /Length 4 >>\nstream\n\xFF\xD8\xFF\xD9\nendstream".to_vec();
        let img_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Im1 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            contents,
            jpeg_img,
        ]);
        assert!(check_form_xobject_expansion_budget(&img_pdf).is_ok());
    }

    #[test]
    fn precheck_propagates_inherited_form_xobject_resources() {
        // Case 1: Parent Form XObject (obj 6) defines /XObject << /F1 7 0 R ... /F14 20 0 R >>;
        // child Form XObjects (objs 7..19) omit /Resources and inherit them across multiple hops.
        let levels = 15usize;
        let mut parent_xobjs = String::new();
        for level in 1..levels {
            let obj_num = 6 + level;
            parent_xobjs.push_str(&format!("/F{level} {obj_num} 0 R "));
        }
        let mut objects: Vec<Vec<u8>> = vec![
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /Font << /F1 4 0 R >> /XObject << /F0 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
        ];
        let page_stream = b"/F0 Do\n";
        let mut obj5 = format!("<< /Length {} >>\nstream\n", page_stream.len()).into_bytes();
        obj5.extend_from_slice(page_stream);
        obj5.extend_from_slice(b"endstream");
        objects.push(obj5);

        // Obj 6: root Form XObject carrying the shared /Resources /XObject map.
        let root_body = b"/F1 Do /F1 Do /F1 Do /F1 Do\n";
        let mut root_form = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << {parent_xobjs}>> >> /Length {} >>\nstream\n",
            root_body.len()
        )
        .into_bytes();
        root_form.extend_from_slice(root_body);
        root_form.extend_from_slice(b"endstream");
        objects.push(root_form);

        // Objs 7..=20: NO /Resources dictionary at all — each inherits from parent Form XObject 6.
        for level in 1..levels {
            let body = if level + 1 < levels {
                let next = level + 1;
                format!("/F{next} Do /F{next} Do /F{next} Do /F{next} Do\n").into_bytes()
            } else {
                b"BT /F1 12 Tf 72 720 Td (Leaf) Tj ET\n".to_vec()
            };
            let mut form = format!(
                "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
                body.len()
            )
            .into_bytes();
            form.extend_from_slice(&body);
            form.extend_from_slice(b"endstream");
            objects.push(form);
        }

        let inherited_dag_pdf = build_pdf(&objects);
        let err = check_form_xobject_expansion_budget(&inherited_dag_pdf).unwrap_err();
        assert!(
            format!("{err:#}").contains("visit budget"),
            "expected inherited-resources DAG rejection, got: {err:#}"
        );

        // Case 2: Multi-hop inheritance where grandparent (Page 3) defines /Cycle -> 7,
        // parent Form (obj 6) only defines /Child -> 7, and Child (obj 7) invokes /Root -> 6.
        let form6_body = b"/Child Do\n";
        let mut form6 = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Resources << /XObject << /Child 7 0 R >> >> /Length {} >>\nstream\n",
            form6_body.len()
        )
        .into_bytes();
        form6.extend_from_slice(form6_body);
        form6.extend_from_slice(b"endstream");
        let form7_body = b"/Root Do\n";
        let mut form7 = format!(
            "<< /Type /XObject /Subtype /Form /FormType 1 /BBox [0 0 100 100] /Length {} >>\nstream\n",
            form7_body.len()
        )
        .into_bytes();
        form7.extend_from_slice(form7_body);
        form7.extend_from_slice(b"endstream");
        let page_contents = b"/Root Do\n";
        let mut obj5_cycle =
            format!("<< /Length {} >>\nstream\n", page_contents.len()).into_bytes();
        obj5_cycle.extend_from_slice(page_contents);
        obj5_cycle.extend_from_slice(b"endstream");
        let multihop_cycle_pdf = build_pdf(&[
            b"<< /Type /Catalog /Pages 2 0 R >>".to_vec(),
            b"<< /Type /Pages /Kids [3 0 R] /Count 1 >>".to_vec(),
            b"<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] /Resources << /XObject << /Root 6 0 R >> >> /Contents 5 0 R >>".to_vec(),
            b"<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>".to_vec(),
            obj5_cycle,
            form6,
            form7,
        ]);
        let err = check_form_xobject_expansion_budget(&multihop_cycle_pdf).unwrap_err();
        assert!(
            format!("{err:#}").contains("visit budget"),
            "expected multi-hop inherited cycle rejection, got: {err:#}"
        );
    }

    #[test]
    fn parse_xobject_entries_handles_50k_unclosed_dicts_linearly() {
        let mut input = b"/XObject << ".repeat(50_000);
        input.extend_from_slice(b"/XObject << /F0 6 0 R >>");

        let t0 = std::time::Instant::now();
        let (inline, indirect) = parse_xobject_entries(&input);
        let elapsed = t0.elapsed();
        assert_eq!(inline, vec![(b"F0".to_vec(), 6)]);
        assert!(indirect.is_empty());
        assert!(
            elapsed < std::time::Duration::from_secs(1),
            "parse_xobject_entries took {elapsed:?} on 50k unclosed /XObject <<"
        );
    }

    #[test]
    #[ignore = "microbenchmark: set FOOTNOTE_RUN_BENCHES=1 to run"]
    fn bench_pdf_extraction() {
        if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none() {
            return;
        }
        let text_layer = include_bytes!("../../../tests/fixtures/text-layer.pdf").to_vec();
        let french = french_winansi_pdf();
        let rotated = rotated_form_xobject_pdf();
        let long_prose = "This digital academic document contains ample selectable text exceeding eighty characters on the page plus a small decorative logo.";
        let small_logo = pdf_with_text_and_image(long_prose, 100, 100);
        let encrypted = encrypted_password_pdf();
        let malformed = b"%PDF-1.4\ntruncated garbage".to_vec();
        let watermark_scan = pdf_with_text_and_image("Scanned watermark 2026!", 500, 600);

        let cases: &[(&str, &[u8], usize, usize)] = &[
            ("text-layer.pdf", &text_layer, 2, 15),
            ("french_diacritics", &french, 2, 15),
            ("rotate90_form_xobject", &rotated, 2, 15),
            ("digital_small_logo (<25%)", &small_logo, 2, 15),
            ("encrypted_fail_closed", &encrypted, 1, 5),
            ("malformed_fail_closed", &malformed, 1, 5),
            ("watermark_scan_ocr (23 chars)", &watermark_scan, 1, 2),
        ];

        let mode = if is_available() {
            "native-pdfium-v1"
        } else {
            "python-fallback"
        };
        println!("mode={mode}");
        for &(name, data, warmup, runs) in cases {
            let mut times_ms = Vec::with_capacity(runs);
            let mut last_tag = String::new();
            for i in 0..(warmup + runs) {
                let t0 = std::time::Instant::now();
                let res = crate::extract::extract(data, "pdf");
                let dt_ms = t0.elapsed().as_secs_f64() * 1000.0;
                last_tag = match &res {
                    Ok(ex) => format!("ok:{}:{}", ex.status, ex.extractor),
                    Err(e) => format!("err:{e}"),
                };
                if i >= warmup {
                    times_ms.push(dt_ms);
                }
            }
            times_ms.sort_by(|a, b| a.total_cmp(b));
            let p50 = times_ms[times_ms.len() / 2];
            println!("{name:<30} | p50={p50:8.3} ms | {last_tag}");
        }
    }
}
