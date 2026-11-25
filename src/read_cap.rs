//! A cap on whole-file `Read`s of large files the code graph does not index (#645).
//!
//! Graph-first reads (#240) answer a whole-file `Read` of an indexed file with its outline. A log, a JSON dump, a generated
//! file or a CSV has no outline, so the same `Read` loads every line into context. This answers it with the file's size,
//! its line count, its first and last lines and a note on how to read part of it. Slices (`offset`/`limit`), images, PDFs
//! and notebooks, and files the user named pass through. The hook never fails closed: any error passes the read.

use serde_json::Value;
use std::{
    fs::{self, File},
    io::{Read, Seek, SeekFrom},
    path::Path,
};

/// Lines at which a whole-file Read of a file outside the graph is answered with a summary instead of the file.
///
/// Measured across 385 recorded sessions (118 whole-file reads of never-indexed files, none above 64 KiB loaded or 1,000 lines, since `Read` itself cuts at 2,000 lines). The pre-registered
/// rule wants 20 caught reads, and the best candidate (500 lines or 32 KiB) catches 18, so the highest candidate ships:
/// the cap is the point where `Read`'s own window starts to cut. Lowering both to 500 lines and 32 KiB would have caught
/// 18 reads (0.9%), median 36 KiB saved each, 6% of them edited later; that needs a larger sample first.
pub(crate) const CAP_LINES: usize = 2000;
/// Bytes at which the same cap applies (see `CAP_LINES` for the measurement). 128 KiB is about 32,000 tokens.
pub(crate) const CAP_BYTES: u64 = 128 * 1024;

/// First and last lines shown, each cut at `SAMPLE_CUT` characters.
const SAMPLE_LINES: usize = 5;
const SAMPLE_CUT: usize = 200;
/// Bytes read from each end of a big file for its first and last lines.
const EDGE: u64 = 64 * 1024;
/// Past this size the lines are not counted, so a huge log costs two small reads.
const COUNT_MAX: u64 = 64 * 1024 * 1024;
/// A transcript larger than this is not scanned for the user's prompts; the read then passes.
const TRANSCRIPT_MAX: u64 = 64 * 1024 * 1024;
/// `Read` / `read_file` handle these themselves (images, PDFs, notebooks, audio, video).
const EXEMPT_EXTENSIONS: &[&str] = &[
    "png", "jpg", "jpeg", "gif", "webp", "bmp", "ico", "svg", "pdf", "ipynb", "mp4", "webm", "mov",
    "mp3", "wav", "ogg", "flac",
];

struct Sample {
    lines: Option<usize>,
    head: Vec<String>,
    tail: Vec<String>,
}

fn is_antigravity(event: &Value) -> bool {
    event.get("toolCall").is_some()
        || event.get("conversationId").is_some()
        || event.get("hookEventName").is_some()
        || event.get("workspacePaths").is_some()
}

fn event_cwd(event: &Value) -> Option<&Path> {
    ["cwd", "workspaceRoot"]
        .into_iter()
        .filter_map(|k| event[k].as_str())
        .find(|s| !s.is_empty())
        .or_else(|| {
            event["workspacePaths"]
                .as_array()
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .map(Path::new)
}

/// The reason to deny a whole-file Claude Code `Read` or Antigravity `read_file`/`view_file`, or `None` to let it through.
/// Call it after the graph-first outline: an indexed file gets its outline, and only what the graph left gets this.
pub(crate) fn cap_instead(event: &Value) -> Option<String> {
    let input = event
        .get("tool_input")
        .or_else(|| event.get("toolInput"))
        .or_else(|| event.get("toolCall").and_then(|tc| tc.get("args")))
        .and_then(Value::as_object)?;
    let has_slice = [
        "offset",
        "limit",
        "StartLine",
        "EndLine",
        "ByteOffset",
        "start_line",
        "end_line",
    ]
    .iter()
    .any(|k| input.get(*k).is_some_and(|v| !v.is_null()));
    if has_slice {
        return None;
    }
    let raw_path = ["file_path", "Path", "path", "AbsolutePath"]
        .iter()
        .filter_map(|k| input.get(*k).and_then(Value::as_str))
        .find(|s| !s.is_empty())?;
    let path_buf = {
        let p = Path::new(raw_path);
        if p.is_relative()
            && let Some(cwd) = event_cwd(event)
        {
            cwd.join(p)
        } else {
            p.to_path_buf()
        }
    };
    let file = path_buf.as_path();
    let ext = file
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if EXEMPT_EXTENSIONS.contains(&ext.as_str()) {
        return None;
    }
    let meta = fs::metadata(file).ok().filter(fs::Metadata::is_file)?;
    let size = meta.len();
    if size < CAP_BYTES && size < CAP_LINES as u64 {
        return None;
    }
    let mut sample = None;
    if size < CAP_BYTES {
        let s = read_sample(file, size)?;
        if s.lines? < CAP_LINES {
            return None;
        }
        sample = Some(s);
    }
    // The prompt is only in the transcript. Without it the hook cannot know the user named the file, so it lets it through.
    if user_named(event, file) != Some(false) {
        return None;
    }
    let Sample { lines, head, tail } = match sample {
        Some(s) => s,
        None => read_sample(file, size)?,
    };
    let numbered = |n: usize, text: &str| format!("{n}: {}", cut(text));
    let first: Vec<String> = head
        .iter()
        .enumerate()
        .map(|(i, t)| numbered(i + 1, t))
        .collect();
    let last: Vec<String> = match lines {
        Some(n) => {
            let start = (n + 1).saturating_sub(tail.len());
            tail.iter()
                .enumerate()
                .filter(|(i, _)| start + i > head.len())
                .map(|(i, t)| numbered(start + i, t))
                .collect()
        }
        None => tail.iter().map(|t| cut(t)).collect(),
    };
    let counted = lines.map_or_else(
        || "more lines than Footnote counts".to_string(),
        |n| format!("{n} line{}", if n == 1 { "" } else { "s" }),
    );
    let mut reason = format!(
        "{} is {} ({counted}), too big to load whole, and Footnote's code graph does not index it. First lines:\n{}",
        file.display(),
        human(size),
        first.join("\n")
    );
    if !last.is_empty() {
        reason.push_str("\nLast lines:\n");
        reason.push_str(&last.join("\n"));
    }
    if is_antigravity(event) {
        reason.push_str(
            "\nRead it again with StartLine and EndLine for the part you need, or search it with grep_search / run_command.",
        );
    } else {
        reason.push_str(
            "\nRead it again with offset and limit for the part you need, or search it with Grep.",
        );
    }
    Some(reason)
}

/// Whether the session's transcript holds a prompt that names this file (its path or its file name) or an attachment of
/// it. `None` when that cannot be told (no transcript, unreadable, too large).
fn user_named(event: &Value, file: &Path) -> Option<bool> {
    let want = normal(&file.to_string_lossy());
    let base = want.rsplit('/').next().filter(|b| !b.is_empty())?;
    if let Some(last_input) = event["lastUserInput"].as_str() {
        let folded = normal(last_input);
        if folded.contains(&want) || folded.contains(base) {
            return Some(true);
        }
    }
    let transcript = event["transcript_path"]
        .as_str()
        .or_else(|| event["transcriptPath"].as_str())
        .filter(|s| !s.is_empty())
        .map(Path::new)?;
    if fs::metadata(transcript).ok()?.len() > TRANSCRIPT_MAX {
        return None;
    }
    let raw = String::from_utf8_lossy(&fs::read(transcript).ok()?).into_owned();
    // ASCII lowercasing keeps every line boundary, so the rows can be matched without parsing each of them.
    let lower = raw.to_ascii_lowercase();
    let plain = !base.contains(['"', '\\']) && !base.chars().any(char::is_control);
    for (row, folded) in raw.lines().zip(lower.lines()) {
        if plain && !folded.contains(base) {
            continue;
        }
        let Ok(row) = serde_json::from_str::<Value>(row) else {
            continue;
        };
        let named = match row["type"].as_str() {
            Some("user") if row["isMeta"] != true => prompt_text(&row["message"]["content"])
                .is_some_and(|t| {
                    let t = normal(&t);
                    t.contains(&want) || t.contains(base)
                }),
            Some("USER_INPUT") => row["content"].as_str().is_some_and(|t| {
                let t = normal(t);
                t.contains(&want) || t.contains(base)
            }),
            Some("attachment") if row["attachment"]["type"] == "file" => {
                let a = &row["attachment"];
                [&a["filename"], &a["content"]["file"]["filePath"]]
                    .iter()
                    .filter_map(|v| v.as_str())
                    .any(|name| normal(name) == want)
            }
            _ => false,
        };
        if named {
            return Some(true);
        }
    }
    Some(false)
}

/// The text a user typed in one transcript message; `None` for a tool result.
fn prompt_text(content: &Value) -> Option<String> {
    match content {
        Value::String(s) => Some(s.clone()),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b["type"] == "tool_result") {
                return None;
            }
            Some(
                blocks
                    .iter()
                    .filter_map(|b| b["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            )
        }
        _ => None,
    }
}

fn normal(s: &str) -> String {
    s.replace('\\', "/").to_ascii_lowercase()
}

/// Line count and the first and last lines. A file small enough is read whole; a big one by its two ends, and its lines are
/// counted by one pass unless it is huge. `None` for a binary file (`Read` answers those itself) or an I/O error.
fn read_sample(path: &Path, size: u64) -> Option<Sample> {
    let mut file = File::open(path).ok()?;
    let binary = |b: &[u8]| b[..b.len().min(8192)].contains(&0);
    if size <= 2 * EDGE {
        let mut buf = Vec::new();
        file.read_to_end(&mut buf).ok()?;
        if binary(&buf) {
            return None;
        }
        let rows = text_lines(&buf);
        let head = rows.iter().take(SAMPLE_LINES).cloned().collect();
        let tail = rows[rows.len().saturating_sub(SAMPLE_LINES)..].to_vec();
        return Some(Sample {
            lines: Some(rows.len()),
            head,
            tail,
        });
    }
    let mut head = vec![0; EDGE as usize];
    file.read_exact(&mut head).ok()?;
    if binary(&head) {
        return None;
    }
    let mut tail = vec![0; EDGE as usize];
    file.seek(SeekFrom::Start(size - EDGE)).ok()?;
    file.read_exact(&mut tail).ok()?;
    let lines = (size <= COUNT_MAX)
        .then(|| count_lines(path, tail.last() != Some(&b'\n')))
        .flatten();
    let rows = text_lines(&tail);
    Some(Sample {
        lines,
        head: text_lines(&head).into_iter().take(SAMPLE_LINES).collect(),
        // The tail's first row starts mid-line.
        tail: rows[1.min(rows.len())..]
            .iter()
            .rev()
            .take(SAMPLE_LINES)
            .rev()
            .cloned()
            .collect(),
    })
}

/// Newlines in the file, plus one when the last line has none.
fn count_lines(path: &Path, unterminated: bool) -> Option<usize> {
    let mut file = File::open(path).ok()?;
    let mut buf = vec![0; 1 << 20];
    let mut n = 0;
    loop {
        let read = file.read(&mut buf).ok()?;
        if read == 0 {
            return Some(n + usize::from(unterminated));
        }
        n += buf[..read].iter().filter(|&&b| b == b'\n').count();
    }
}

/// The lines of some bytes, lossily decoded, without the empty row after a final newline.
fn text_lines(buf: &[u8]) -> Vec<String> {
    let mut rows: Vec<String> = String::from_utf8_lossy(buf)
        .split('\n')
        .map(|l| l.trim_end_matches('\r').to_string())
        .collect();
    if buf.last() == Some(&b'\n') {
        rows.pop();
    }
    rows
}

fn cut(line: &str) -> String {
    match line.char_indices().nth(SAMPLE_CUT) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_string(),
    }
}

fn human(bytes: u64) -> String {
    const MIB: u64 = 1 << 20;
    if bytes >= MIB {
        format!("{:.1} MiB", bytes as f64 / MIB as f64)
    } else {
        format!("{:.1} KiB", bytes as f64 / 1024.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A project folder with a transcript that holds the given user rows, and a hook event reading `name` from it.
    struct Fixture {
        dir: tempfile::TempDir,
        rows: Vec<Value>,
    }

    impl Fixture {
        fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                rows: vec![],
            }
        }
        fn file(&self, name: &str, content: &[u8]) -> String {
            let path = self.dir.path().join(name);
            fs::write(&path, content).unwrap();
            path.to_string_lossy().into_owned()
        }
        fn prompt(mut self, text: &str) -> Self {
            self.rows
                .push(json!({"type": "user", "message": {"role": "user", "content": text}}));
            self
        }
        fn attach(mut self, path: &str) -> Self {
            self.rows.push(json!({"type": "attachment",
                "attachment": {"type": "file", "filename": path, "content": {"type": "text", "file": {"filePath": path}}}}));
            self
        }
        fn event(&self, input: Value) -> Value {
            let transcript = self.dir.path().join("session.jsonl");
            let body: Vec<String> = self.rows.iter().map(Value::to_string).collect();
            fs::write(&transcript, body.join("\n")).unwrap();
            json!({"hook_event_name": "PreToolUse", "tool_name": "Read",
                "transcript_path": transcript, "tool_input": input})
        }
    }

    fn numbered_lines(n: usize) -> Vec<u8> {
        (1..=n)
            .map(|i| format!("row {i}\n"))
            .collect::<String>()
            .into_bytes()
    }

    #[test]
    fn a_long_unindexed_file_gets_its_size_edges_and_a_note() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        let reason = cap_instead(&f.event(json!({"file_path": path}))).unwrap();
        assert!(reason.contains("2500 lines"), "{reason}");
        assert!(reason.contains("KiB"), "{reason}");
        assert!(reason.contains("1: row 1\n2: row 2"), "{reason}");
        assert!(reason.contains("2500: row 2500"), "{reason}");
        assert!(!reason.contains("row 1000"), "{reason}");
        assert!(
            reason.contains("offset and limit") && reason.contains("Grep"),
            "{reason}"
        );
    }

    #[test]
    fn a_wide_file_is_capped_on_bytes_and_a_huge_one_is_sampled_by_its_ends() {
        let f = Fixture::new();
        let wide = f.file("dump.json", &vec![b'x'; 200 * 1024]);
        let reason = cap_instead(&f.event(json!({"file_path": wide}))).unwrap();
        assert!(reason.contains("200.0 KiB (1 line)"), "{reason}");
        // Three MiB of short lines: counted by one pass, first and last lines from the two ends.
        let huge = f.file("big.csv", &numbered_lines(400_000));
        let reason = cap_instead(&f.event(json!({"file_path": huge}))).unwrap();
        assert!(reason.contains("400000 lines"), "{reason}");
        assert!(reason.contains("1: row 1\n"), "{reason}");
        assert!(reason.contains("400000: row 400000"), "{reason}");
        assert!(reason.contains("399996: row 399996"), "{reason}");
    }

    #[test]
    fn a_file_under_both_limits_passes_through() {
        let f = Fixture::new();
        let path = f.file("small.log", &numbered_lines(1999));
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
        let missing = f
            .dir
            .path()
            .join("missing.log")
            .to_string_lossy()
            .into_owned();
        assert_eq!(cap_instead(&f.event(json!({"file_path": missing}))), None);
    }

    #[test]
    fn a_slice_passes_through() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        for extra in [json!({"offset": 10}), json!({"limit": 100})] {
            let mut input = json!({"file_path": path});
            input
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert_eq!(cap_instead(&f.event(input)), None);
        }
    }

    #[test]
    fn images_pdfs_and_notebooks_are_exempt() {
        let f = Fixture::new();
        for name in ["shot.png", "photo.JPG", "paper.pdf", "analysis.ipynb"] {
            let path = f.file(name, &numbered_lines(2500));
            assert_eq!(
                cap_instead(&f.event(json!({"file_path": path}))),
                None,
                "{name}"
            );
        }
    }

    #[test]
    fn a_file_the_user_named_in_a_prompt_is_exempt() {
        let f = Fixture::new().prompt("Please read Build.LOG and tell me why it failed");
        let named = f.file("build.log", &numbered_lines(2500));
        let other = f.file("other.log", &numbered_lines(2500));
        assert_eq!(cap_instead(&f.event(json!({"file_path": named}))), None);
        assert!(cap_instead(&f.event(json!({"file_path": other}))).is_some());
        // The full path counts too, in either slash style.
        let f = Fixture::new();
        let path = f.file("trace.log", &numbered_lines(2500));
        let f = f.prompt(&format!("look at {}", path.replace('\\', "/")));
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
    }

    #[test]
    fn an_attached_file_is_exempt() {
        let f = Fixture::new();
        let path = f.file("data.csv", &numbered_lines(2500));
        let other = f.file("rows.csv", &numbered_lines(2500));
        let f = f.attach(&path);
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
        assert!(cap_instead(&f.event(json!({"file_path": other}))).is_some());
    }

    #[test]
    fn a_tool_result_that_mentions_the_file_does_not_exempt_it() {
        let mut f = Fixture::new();
        let path = f.file("noisy.log", &numbered_lines(2500));
        f.rows.push(
            json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t", "content": "noisy.log is 2500 lines"}]}}),
        );
        assert!(cap_instead(&f.event(json!({"file_path": path}))).is_some());
    }

    #[test]
    fn without_a_readable_transcript_the_read_passes() {
        let f = Fixture::new();
        let path = f.file("run.log", &numbered_lines(2500));
        let mut event = f.event(json!({"file_path": path}));
        event["transcript_path"] = json!(f.dir.path().join("gone.jsonl"));
        assert_eq!(cap_instead(&event), None);
        event.as_object_mut().unwrap().remove("transcript_path");
        assert_eq!(cap_instead(&event), None);
    }

    #[test]
    fn a_binary_file_passes_through() {
        let f = Fixture::new();
        let path = f.file("blob.bin", &vec![0u8; 300 * 1024]);
        assert_eq!(cap_instead(&f.event(json!({"file_path": path}))), None);
    }

    #[test]
    fn antigravity_read_file_caps_huge_unindexed_files_and_respects_slices_and_user_prompts() {
        let f = Fixture::new();
        let path = f.file("server.log", &numbered_lines(2500));
        let transcript = f.dir.path().join("agy-transcript.jsonl");
        fs::write(
            &transcript,
            json!({"type": "USER_INPUT", "content": "Check why the deployment failed"}).to_string(),
        )
        .unwrap();

        let agy_event = |args: Value, last_input: &str| {
            json!({
                "hookEventName": "PreToolUse",
                "conversationId": "conv-agy-1",
                "transcriptPath": transcript,
                "lastUserInput": last_input,
                "toolCall": {
                    "id": "t1",
                    "name": "read_file",
                    "args": args,
                }
            })
        };

        // Whole-file read of huge unindexed file gets Antigravity StartLine/EndLine guidance.
        let reason = cap_instead(&agy_event(json!({"Path": path}), "Check why it failed")).unwrap();
        assert!(reason.contains("2500 lines"), "{reason}");
        assert!(reason.contains("StartLine and EndLine"), "{reason}");
        assert!(!reason.contains("offset and limit"), "{reason}");

        // Explicit StartLine or EndLine slice always passes through.
        assert_eq!(
            cap_instead(&agy_event(
                json!({"Path": path, "StartLine": 1, "EndLine": 100}),
                "Check why it failed",
            )),
            None
        );

        // Named in lastUserInput passes through.
        assert_eq!(
            cap_instead(&agy_event(
                json!({"Path": path}),
                "Please inspect server.log completely",
            )),
            None
        );

        // Named in Antigravity transcript USER_INPUT row passes through.
        let transcript_named = f.dir.path().join("agy-named.jsonl");
        fs::write(
            &transcript_named,
            json!({"type": "USER_INPUT", "content": "Look at server.log"}).to_string(),
        )
        .unwrap();
        let ev_named = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-agy-1",
            "transcriptPath": transcript_named,
            "toolCall": {"name": "read_file", "args": {"Path": path}}
        });
        assert_eq!(cap_instead(&ev_named), None);

        // Missing transcript fails open.
        let ev_no_tx = json!({
            "hookEventName": "PreToolUse",
            "conversationId": "conv-agy-1",
            "toolCall": {"name": "read_file", "args": {"Path": path}}
        });
        assert_eq!(cap_instead(&ev_no_tx), None);
    }
}
