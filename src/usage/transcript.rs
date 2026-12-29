//! Capped `.zstd`/plain transcript streaming and shared agent tool-event extractors.

use anyhow::Result;
use serde::Deserialize;
use serde_json::Value;
use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// Maximum Zstandard dictionary window log allowed when decoding agent sessions (128 MiB).
pub(crate) const ZSTD_SESSION_WINDOW_LOG: u32 = 27;
/// Maximum decoded byte count accepted from one `.zstd` agent session file (128 MiB).
pub(crate) const MAX_ZSTD_SESSION_BYTES: u64 = 1 << ZSTD_SESSION_WINDOW_LOG;
/// Longest line handed to a transcript parser. Longer lines are skipped without unbounded allocation.
pub(crate) const MAX_LINE_BYTES: usize = 16 << 20;

/// Result of reading one `\n`-terminated line (or trailing EOF fragment) with a byte cap.
pub(crate) enum CappedLine {
    Eof,
    /// Complete line (excluding `\n`) and total raw bytes consumed (including `\n`).
    Line {
        consumed: u64,
        oversized: bool,
    },
    /// Trailing bytes at EOF without a terminating `\n`, and total raw bytes consumed.
    Partial {
        consumed: u64,
        oversized: bool,
    },
}

/// Read one `\n`-terminated line or trailing EOF fragment up to `max_len` bytes, discarding
/// oversized line bodies while streaming so `buf` never grows past `max_len`.
pub(crate) fn read_capped_line_part(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> std::io::Result<CappedLine> {
    buf.clear();
    let mut oversized = false;
    let mut consumed = 0u64;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return if consumed == 0 {
                Ok(CappedLine::Eof)
            } else {
                Ok(CappedLine::Partial {
                    consumed,
                    oversized,
                })
            };
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            if !oversized && buf.len() + pos <= max_len {
                buf.extend_from_slice(&available[..pos]);
            } else {
                oversized = true;
                buf.clear();
            }
            let step = pos + 1;
            reader.consume(step);
            consumed += step as u64;
            return Ok(CappedLine::Line {
                consumed,
                oversized,
            });
        }
        let len = available.len();
        if !oversized && buf.len() + len <= max_len {
            buf.extend_from_slice(available);
        } else {
            oversized = true;
            buf.clear();
        }
        reader.consume(len);
        consumed += len as u64;
    }
}

/// Read one `\n`-terminated line up to `max_len` bytes, discarding oversized lines while streaming
/// so `buf` never grows past `max_len`.
pub(crate) fn read_capped_line(
    reader: &mut impl BufRead,
    buf: &mut Vec<u8>,
    max_len: usize,
) -> std::io::Result<bool> {
    loop {
        match read_capped_line_part(reader, buf, max_len)? {
            CappedLine::Eof => return Ok(false),
            CappedLine::Line {
                oversized: true, ..
            } => continue,
            CappedLine::Line {
                oversized: false, ..
            } => return Ok(true),
            CappedLine::Partial { oversized, .. } => return Ok(!oversized && !buf.is_empty()),
        }
    }
}

/// Hands each line (without its trailing `\r`/`\n`) to `each`, never buffering more than `max_line_bytes`.
pub(crate) fn each_bounded_line_with_limit(
    mut reader: impl BufRead,
    max_line_bytes: usize,
    mut each: impl FnMut(&[u8]),
) -> Result<()> {
    let mut line = Vec::with_capacity(4096.min(max_line_bytes));
    while read_capped_line(&mut reader, &mut line, max_line_bytes)? {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        each(&line);
    }
    Ok(())
}

/// Decode a `.zstd` stream line-by-line up to `limit` decoded bytes.
/// Returns `Ok(true)` if the decoded stream exceeded `limit` and was truncated.
pub(crate) fn stream_zstd_lines_allowing_truncation(
    input: impl Read,
    limit: u64,
    max_line_bytes: usize,
    each: impl FnMut(&[u8]),
) -> Result<bool> {
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(ZSTD_SESSION_WINDOW_LOG)?;
    {
        let reader = BufReader::new((&mut decoder).take(limit));
        each_bounded_line_with_limit(reader, max_line_bytes, each)?;
    }
    Ok(decoder.read(&mut [0])? != 0)
}

/// Decode a `.zstd` stream line-by-line up to `limit` decoded bytes, erroring if it exceeds `limit`.
pub(crate) fn stream_zstd_lines(
    input: impl Read,
    limit: u64,
    each: impl FnMut(&[u8]),
) -> Result<()> {
    let truncated = stream_zstd_lines_allowing_truncation(input, limit, MAX_LINE_BYTES, each)?;
    anyhow::ensure!(
        !truncated,
        "Zstandard session exceeds the {limit}-byte decoded size limit"
    );
    Ok(())
}

/// Stream a `.zstd` or plain transcript file line-by-line with symlink rejection and caps.
/// Returns `Ok(true)` when a `.zstd` transcript exceeded `max_zstd_bytes` and was truncated.
pub(crate) fn stream_transcript_lines(
    path: &Path,
    max_zstd_bytes: u64,
    max_line_bytes: usize,
    each: impl FnMut(&[u8]),
) -> Result<bool> {
    footnote_core::no_links(path)?;
    let f = footnote_core::state::open_regular_read(path)?;
    let len = f.metadata()?.len();
    if path.extension().is_some_and(|x| x == "zstd") {
        stream_zstd_lines_allowing_truncation(f.take(len), max_zstd_bytes, max_line_bytes, each)
    } else {
        let reader = BufReader::new(f.take(len));
        each_bounded_line_with_limit(reader, max_line_bytes, each)?;
        Ok(false)
    }
}

/// Stream lines from the last `max_bytes` of a plain transcript or the first `max_bytes` of a `.zstd` transcript.
/// Rejects symlinks via [`footnote_core::no_links`].
#[cfg(feature = "memory")]
pub(crate) fn stream_transcript_tail_lines(
    path: &Path,
    max_bytes: u64,
    max_line_bytes: usize,
    mut each: impl FnMut(&[u8]),
) -> Result<()> {
    use std::io::{Seek, SeekFrom};
    footnote_core::no_links(path)?;
    let mut file = footnote_core::state::open_regular_read(path)?;
    let len = file.metadata()?.len();
    if path.extension().is_some_and(|e| e == "zstd") {
        let mut decoder = zstd::stream::read::Decoder::new(file.take(len))?;
        decoder.window_log_max(ZSTD_SESSION_WINDOW_LOG)?;
        let reader = BufReader::new((&mut decoder).take(max_bytes));
        each_bounded_line_with_limit(reader, max_line_bytes, &mut each)?;
        return Ok(());
    }
    let mut reader = if len > max_bytes {
        file.seek(SeekFrom::Start(len - max_bytes))?;
        let mut br = BufReader::new(file.take(max_bytes));
        // Discard only the partial first line up to and including its first `\n`, even when longer than `max_line_bytes`.
        loop {
            let available = br.fill_buf()?;
            if available.is_empty() {
                break;
            }
            if let Some(pos) = available.iter().position(|&b| b == b'\n') {
                br.consume(pos + 1);
                break;
            }
            let n = available.len();
            br.consume(n);
        }
        br
    } else {
        BufReader::new(file.take(max_bytes))
    };
    let mut line = Vec::with_capacity(4096.min(max_line_bytes));
    while read_capped_line(&mut reader, &mut line, max_line_bytes)? {
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        each(&line);
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn read_zstd_session(input: impl Read, limit: u64) -> Result<Vec<u8>> {
    let mut decoder = zstd::stream::read::Decoder::new(input)?;
    decoder.window_log_max(ZSTD_SESSION_WINDOW_LOG)?;
    let mut decoded = Vec::new();
    (&mut decoder).take(limit).read_to_end(&mut decoded)?;
    anyhow::ensure!(
        decoder.read(&mut [0])? == 0,
        "Zstandard session exceeds the {limit}-byte decoded size limit"
    );
    Ok(decoded)
}

/// Unwrap Antigravity's JSON-encoded string arg values (e.g. `"\"C:\\\\foo\\\\SKILL.md\""` -> `"C:\\foo\\SKILL.md"`).
pub(crate) fn unwrap_agy_arg_str(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.starts_with('"')
        && trimmed.ends_with('"')
        && let Ok(inner) = serde_json::from_str::<String>(trimmed)
    {
        return Cow::Owned(inner);
    }
    Cow::Borrowed(raw)
}

/// Byte length of text contained in a tool result JSON value (`String` or `[{ "text": ... }]`).
pub(crate) fn tool_result_bytes(v: &Value) -> u64 {
    match v {
        Value::String(s) => s.len() as u64,
        Value::Array(items) => items
            .iter()
            .map(|it| {
                it.get("text")
                    .and_then(Value::as_str)
                    .map_or(0, |s| s.len() as u64)
            })
            .sum(),
        _ => 0,
    }
}

/// Extract a command string from a Codex tool call argument payload (raw string, JSON string, or object).
pub(crate) fn extract_codex_cmd(raw: Option<&Value>) -> Option<String> {
    let v = raw?;
    if let Some(s) = v.as_str() {
        let trimmed = s.trim();
        if trimmed.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<Value>(trimmed)
        {
            return extract_codex_cmd(Some(&parsed));
        }
        return (!trimmed.is_empty()).then(|| trimmed.to_string());
    }
    if let Some(obj) = v.as_object() {
        for key in ["cmd", "command", "CommandLine"] {
            if let Some(val) = obj.get(key) {
                if let Some(s) = val.as_str() {
                    return Some(s.to_string());
                }
                if let Some(arr) = val.as_array() {
                    let joined: Vec<&str> = arr.iter().filter_map(Value::as_str).collect();
                    if !joined.is_empty() {
                        return Some(joined.join(" "));
                    }
                }
            }
        }
    }
    None
}

/// The text after the `Exit code ` marker a Claude Code shell result starts with when the command failed.
pub(crate) fn parse_exit_code_prefix(text: &str) -> Option<&str> {
    text.trim_start().strip_prefix("Exit code ")
}

/// An RFC 3339 timestamp from a transcript row.
#[cfg(feature = "memory")]
pub(crate) fn parse_rfc3339(ts: &str) -> Option<time::OffsetDateTime> {
    time::OffsetDateTime::parse(ts, &time::format_description::well_known::Rfc3339).ok()
}

// JSONL row structs shared by the transcript readers (`fix_capture`, `skill_outcomes`). They borrow from the line, and
// each reader looks only at the fields it needs; the superset is cheap because serde skips what a row lacks.

/// A Codex command: one string, or an argv.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum CommandValue<'a> {
    Str(#[serde(borrow)] Cow<'a, str>),
    Args(#[serde(borrow)] Vec<Cow<'a, str>>),
}

#[derive(Deserialize)]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) struct TextBlock<'a> {
    #[serde(default, borrow, rename = "type")]
    pub(crate) kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) text: Option<Cow<'a, str>>,
}

/// A tool result's content: a string, text blocks, or anything else.
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ResultContent<'a> {
    Str(#[serde(borrow)] Cow<'a, str>),
    Blocks(#[serde(borrow)] Vec<TextBlock<'a>>),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize, Default)]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) struct CodexDuration {
    pub(crate) secs: Option<i64>,
    pub(crate) nanos: Option<i64>,
}

#[derive(Deserialize, Default)]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) struct CodexFileChange<'a> {
    #[serde(default, borrow, rename = "type")]
    pub(crate) kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) move_path: Option<Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) struct CodexItem<'a> {
    #[serde(default, borrow, rename = "type")]
    pub(crate) kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) cwd: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) status: Option<Cow<'a, str>>,
    #[serde(default)]
    pub(crate) exit_code: Option<i64>,
    #[serde(default)]
    pub(crate) duration: Option<CodexDuration>,
    #[serde(default, borrow)]
    pub(crate) command: Option<CommandValue<'a>>,
    #[serde(default, borrow)]
    pub(crate) changes: Option<HashMap<Cow<'a, str>, CodexFileChange<'a>>>,
}

#[derive(Deserialize, Default)]
pub(crate) struct CodexPayload<'a> {
    #[serde(default, borrow, rename = "type")]
    pub(crate) kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) item: Option<CodexItem<'a>>,
}

#[derive(Deserialize, Default)]
#[cfg_attr(not(feature = "memory"), allow(dead_code))]
pub(crate) struct ClaudeInput<'a> {
    #[serde(default)]
    pub(crate) run_in_background: Option<bool>,
    #[serde(default, borrow)]
    pub(crate) command: Option<Cow<'a, str>>,
    #[serde(default, borrow, rename = "CommandLine")]
    pub(crate) command_line: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) file_path: Option<Cow<'a, str>>,
}

#[derive(Deserialize, Default)]
pub(crate) struct ClaudePart<'a> {
    #[serde(default, borrow, rename = "type")]
    pub(crate) kind: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) id: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) name: Option<Cow<'a, str>>,
    #[serde(default, borrow)]
    pub(crate) tool_use_id: Option<Cow<'a, str>>,
    #[serde(default)]
    pub(crate) is_error: Option<bool>,
    #[serde(default, borrow)]
    pub(crate) input: Option<ClaudeInput<'a>>,
    #[serde(default, borrow)]
    pub(crate) content: Option<ResultContent<'a>>,
}

#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum ClaudeMsgContent<'a> {
    Parts(#[serde(borrow)] Vec<ClaudePart<'a>>),
    Other(serde::de::IgnoredAny),
}

#[derive(Deserialize, Default)]
pub(crate) struct ClaudeMessage<'a> {
    #[serde(default, borrow)]
    pub(crate) content: Option<ClaudeMsgContent<'a>>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn read_capped_line_and_bounded_stream_skip_oversized_lines() {
        let data = b"ok\r\n01234567890123456789\nend\n";
        let mut lines = Vec::new();
        each_bounded_line_with_limit(data.as_slice(), 16, |line| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(lines, vec!["ok", "end"]);
    }

    #[test]
    fn stream_transcript_lines_handles_plain_and_zstd_with_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let plain = dir.path().join("sess.jsonl");
        let zstd_path = dir.path().join("sess.jsonl.zstd");
        let body = "{\"a\":1}\n{\"b\":2}\n";
        std::fs::write(&plain, body).unwrap();
        std::fs::write(&zstd_path, zstd::encode_all(body.as_bytes(), 0).unwrap()).unwrap();

        let mut plain_lines = Vec::new();
        assert!(
            !stream_transcript_lines(&plain, 1024, 1024, |l| {
                plain_lines.push(String::from_utf8_lossy(l).into_owned());
            })
            .unwrap()
        );
        assert_eq!(plain_lines, vec![r#"{"a":1}"#, r#"{"b":2}"#]);

        let mut zstd_lines = Vec::new();
        assert!(
            !stream_transcript_lines(&zstd_path, 1024, 1024, |l| {
                zstd_lines.push(String::from_utf8_lossy(l).into_owned());
            })
            .unwrap()
        );
        assert_eq!(zstd_lines, plain_lines);

        // Truncated zstd reports Ok(true)
        let mut cut = Vec::new();
        assert!(
            stream_transcript_lines(&zstd_path, 8, 1024, |l| {
                cut.push(String::from_utf8_lossy(l).into_owned());
            })
            .unwrap()
        );
    }

    #[test]
    fn agy_unwrap_and_codex_cmd_and_result_bytes() {
        assert_eq!(
            unwrap_agy_arg_str(r#""C:\\foo\\SKILL.md""#),
            r"C:\foo\SKILL.md"
        );
        assert_eq!(unwrap_agy_arg_str("plain"), "plain");

        assert_eq!(
            extract_codex_cmd(Some(&json!(r#"{"cmd":["cargo","test"]}"#))).as_deref(),
            Some("cargo test")
        );
        assert_eq!(
            extract_codex_cmd(Some(&json!({"CommandLine": "git status"}))).as_deref(),
            Some("git status")
        );
        assert_eq!(extract_codex_cmd(Some(&json!("  "))), None);

        assert_eq!(tool_result_bytes(&json!("hello")), 5);
        assert_eq!(
            tool_result_bytes(&json!([{"text": "ab"}, {"text": "cde"}])),
            5
        );
        assert_eq!(tool_result_bytes(&json!({})), 0);
    }

    #[cfg(feature = "memory")]
    #[test]
    fn stream_transcript_tail_lines_preserves_line_after_oversized_boundary_line() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tail.jsonl");
        let long_line = "x".repeat(40);
        let content = format!("head\n{long_line}\n{{\"ok\":true}}\n");
        std::fs::write(&path, &content).unwrap();

        // Seek lands inside `long_line`, leaving > max_line_bytes (16) before its `\n`.
        let max_bytes = (30 + 1 + r#"{"ok":true}"#.len() + 1) as u64;
        let mut lines = Vec::new();
        stream_transcript_tail_lines(&path, max_bytes, 16, |line| {
            lines.push(String::from_utf8_lossy(line).into_owned());
        })
        .unwrap();
        assert_eq!(lines, vec![r#"{"ok":true}"#]);
    }
}
