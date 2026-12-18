//! Identify a test recovery from the host's transcript, without storing commands or tool output.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
};

const MAX_SCAN: u64 = 2 * 1024 * 1024;
const MAX_PENDING: usize = 16;
const MAX_FILES: usize = 12;

#[derive(Default, Deserialize, Serialize)]
pub(crate) struct Capture {
    source: String,
    offset: u64,
    failed: Vec<FailedTest>,
    #[serde(default)]
    running: HashMap<String, Action>,
}

#[derive(Deserialize, Serialize)]
struct FailedTest {
    key: String,
    files: Vec<String>,
    failed_at: i64,
    last_edit_at: i64,
}

#[derive(Deserialize, Serialize)]
enum Action {
    Test(String, i64),
    Edit(String),
    Commit,
}

/// What one scan of the new transcript lines found (#693). Paths are repo-relative and inside the checkout.
#[derive(Default)]
pub(crate) struct Scan {
    /// Files of a recovery: a test failed, files were edited, and the same test passed.
    pub(crate) offer: Option<Vec<String>>,
    /// Tool calls that completed (Claude Code `tool_result`, Codex command and file-change items).
    pub(crate) steps: u64,
    /// Files completed edits wrote, oldest first, at most `MAX_FILES`.
    pub(crate) touched: Vec<String>,
    /// A `git commit` command completed in this checkout.
    pub(crate) commit: bool,
    /// More than `MAX_SCAN` was new since the last scan and only the newest part was read.
    pub(crate) gap: bool,
}

impl Capture {
    fn sync(&mut self, transcript: &str, cwd: &str, len: u64) {
        let source = footnote_core::hash(format!("{transcript}\0{cwd}").as_bytes());
        if self.source != source || self.offset > len {
            *self = Self {
                source,
                offset: len,
                ..Self::default()
            };
        }
    }

    pub(crate) fn start(&mut self, transcript: &str, cwd: &str) {
        if let Ok(meta) = fs::metadata(transcript) {
            self.sync(transcript, cwd, meta.len());
        }
    }

    #[cfg(test)]
    pub(crate) fn scan(&mut self, transcript: &str, cwd: &str) -> Scan {
        self.read(transcript, cwd).unwrap_or_default()
    }

    pub(crate) fn next_scan_from(&mut self, transcript: &str, cwd: &str, len: u64) -> Option<u64> {
        self.sync(transcript, cwd, len);
        let bounded = len - self.offset > MAX_SCAN;
        let from = if bounded { len - MAX_SCAN } else { self.offset };
        (from < len).then_some(from)
    }

    pub(crate) fn scan_slice(
        &mut self,
        transcript: &str,
        cwd: &str,
        len: u64,
        base_from: u64,
        buf: &[u8],
    ) -> Scan {
        self.sync(transcript, cwd, len);
        let bounded = len - self.offset > MAX_SCAN;
        let from = if bounded {
            self.failed.clear();
            self.running.clear();
            len - MAX_SCAN
        } else {
            self.offset
        };
        if from >= len || from < base_from {
            return Scan::default();
        }
        let start = (from - base_from) as usize;
        let Some(bytes) = buf.get(start..) else {
            return Scan::default();
        };
        self.process_bytes(cwd, from, bounded, bytes)
            .unwrap_or_default()
    }

    #[cfg(test)]
    fn read(&mut self, transcript: &str, cwd: &str) -> Option<Scan> {
        use std::io::{Seek, SeekFrom};
        let mut file = fs::File::open(transcript).ok()?;
        let len = file.metadata().ok()?.len();
        self.sync(transcript, cwd, len);
        let bounded = len - self.offset > MAX_SCAN;
        let from = if bounded {
            self.failed.clear();
            self.running.clear();
            len - MAX_SCAN
        } else {
            self.offset
        };
        if from == len {
            return None;
        }
        file.seek(SeekFrom::Start(from)).ok()?;
        let mut bytes = Vec::new();
        file.take(len - from).read_to_end(&mut bytes).ok()?;
        self.process_bytes(cwd, from, bounded, &bytes)
    }

    fn process_bytes(&mut self, cwd: &str, from: u64, bounded: bool, bytes: &[u8]) -> Option<Scan> {
        let end = bytes.iter().rposition(|&byte| byte == b'\n')? + 1;
        self.offset = from + end as u64;
        let chunk = &bytes[..end];
        let chunk = if bounded {
            // The first line might start in the middle of a tool event.
            let first = chunk.iter().position(|&byte| byte == b'\n')?;
            &chunk[first + 1..]
        } else {
            chunk
        };
        let cwd = fs::canonicalize(cwd).ok()?;
        let root = checkout_of(&cwd)?;
        let mut scan = self.events(chunk, &cwd, root);
        scan.gap = bounded;
        Some(scan)
    }

    fn events(&mut self, bytes: &[u8], cwd: &Path, root: &Path) -> Scan {
        self.events_into(bytes, cwd, root, &mut Vec::new())
    }

    fn events_into(
        &mut self,
        bytes: &[u8],
        cwd: &Path,
        root: &Path,
        recoveries: &mut Vec<i64>,
    ) -> Scan {
        let mut running = std::mem::take(&mut self.running);
        let mut scan = Scan::default();
        let needles = [
            "\"CommandExecution\"",
            "\"FileChange\"",
            "\"tool_use\"",
            "\"tool_result\"",
        ]
        .map(memchr::memmem::Finder::new);
        // Every call of a session names the same few directories: resolve each once per scan.
        let mut dirs = HashMap::new();
        for line in bytes.split(|&byte| byte == b'\n') {
            if !needles.iter().any(|needle| needle.find(line).is_some()) {
                continue;
            }
            self.process_line(
                line,
                cwd,
                root,
                &mut running,
                &mut dirs,
                &mut scan,
                recoveries,
            );
        }
        if running.len() > 256 {
            running.clear();
        }
        self.running = running;
        scan
    }

    #[allow(clippy::too_many_arguments)]
    fn process_line(
        &mut self,
        line: &[u8],
        cwd: &Path,
        root: &Path,
        running: &mut HashMap<String, Action>,
        dirs: &mut HashMap<String, bool>,
        scan: &mut Scan,
        recoveries: &mut Vec<i64>,
    ) {
        let Ok(row) = serde_json::from_slice::<Value>(line) else {
            return;
        };
        scan.steps += completed_calls(&row);
        let Some(at) = timestamp(&row) else {
            return;
        };
        if row["type"] == "event_msg" && row["payload"]["type"] == "item_completed" {
            let item = &row["payload"]["item"];
            match item["type"].as_str() {
                Some("CommandExecution") => {
                    if codex_status(item) == Some(true)
                        && same_directory(dirs, &item["cwd"], cwd)
                        && codex_raw(item).is_some_and(|raw| mentions_commit(&raw))
                    {
                        scan.commit = true;
                    }
                    if let (Some(ok), Some(key)) = (codex_status(item), codex_key(item))
                        && same_directory(dirs, &item["cwd"], cwd)
                    {
                        let event_time = if ok {
                            command_start(item, at)
                        } else {
                            Some(at)
                        };
                        if let Some(event_time) = event_time {
                            self.test(key, ok, event_time, &mut scan.offer, recoveries);
                        }
                    }
                }
                Some("FileChange") if item["status"] == "completed" => {
                    if let Some(changes) = item["changes"].as_object() {
                        for (path, change) in changes {
                            if matches!(change["type"].as_str(), Some("add" | "update")) {
                                self.edit(
                                    change["move_path"].as_str().unwrap_or(path),
                                    cwd,
                                    root,
                                    at,
                                    &mut scan.touched,
                                );
                            }
                        }
                    }
                }
                _ => {}
            }
            return;
        }
        let Some(parts) = row["message"]["content"].as_array() else {
            return;
        };
        for part in parts {
            match part["type"].as_str() {
                Some("tool_use") if row["type"] == "assistant" => {
                    if let (Some(id), Some(action)) = (part["id"].as_str(), claude_action(part, at))
                        && same_directory(dirs, &row["cwd"], cwd)
                    {
                        running.insert(id.to_owned(), action);
                    }
                }
                Some("tool_result") if row["type"] == "user" => {
                    let Some(action) = part["tool_use_id"]
                        .as_str()
                        .and_then(|id| running.remove(id))
                    else {
                        continue;
                    };
                    let result = &row["toolUseResult"];
                    match action {
                        Action::Test(key, started_at) => {
                            if let Some(ok) = claude_status(part, result) {
                                self.test(
                                    key,
                                    ok,
                                    if ok { started_at } else { at },
                                    &mut scan.offer,
                                    recoveries,
                                );
                            }
                        }
                        Action::Edit(path)
                            if part["is_error"] != true
                                && same_checkout_file(
                                    result["filePath"].as_str(),
                                    &path,
                                    cwd,
                                    root,
                                ) =>
                        {
                            self.edit(&path, cwd, root, at, &mut scan.touched);
                        }
                        Action::Commit if part["is_error"] != true => scan.commit = true,
                        Action::Edit(_) | Action::Commit => {}
                    }
                }
                _ => {}
            }
        }
    }

    fn test(
        &mut self,
        key: String,
        ok: bool,
        at: i64,
        offer: &mut Option<Vec<String>>,
        recoveries: &mut Vec<i64>,
    ) {
        let previous = self.failed.iter().position(|test| test.key == key);
        if let Some(index) = previous {
            let before = self.failed.remove(index);
            // A parallel test may complete after an edit even though it started before it.
            if ok && !before.files.is_empty() && at >= before.last_edit_at {
                recoveries.push(to_unix_ms(at));
                if offer.is_none() {
                    *offer = Some(before.files);
                }
            }
        }
        if !ok {
            if self.failed.len() == MAX_PENDING {
                self.failed.remove(0);
            }
            self.failed.push(FailedTest {
                key,
                files: vec![],
                failed_at: at,
                last_edit_at: at,
            });
        }
    }

    fn edit(&mut self, path: &str, cwd: &Path, root: &Path, at: i64, touched: &mut Vec<String>) {
        // An explicit path from a completed edit is still untrusted. Resolve it inside this checkout.
        let Some(file) = checkout_file(path, cwd, root) else {
            return;
        };
        remember_recent(touched, &file);
        for test in &mut self.failed {
            if at >= test.failed_at {
                test.last_edit_at = test.last_edit_at.max(at);
                if test.files.len() < MAX_FILES && !test.files.contains(&file) {
                    test.files.push(file.clone());
                }
            }
        }
    }
}

fn to_unix_ms(ts: i64) -> i64 {
    if ts >= 1_000_000_000_000_000 {
        ts / 1_000
    } else if ts < 1_000_000_000_000 {
        ts * 1_000
    } else {
        ts
    }
}

/// Scans `transcript` for test recoveries in `cwd`'s checkout and returns their Unix-millisecond timestamps.
pub(crate) fn scan_recovery_timestamps(transcript: &Path, cwd: &Path) -> Vec<i64> {
    use std::io::{BufRead, Seek, SeekFrom};
    const MAX_RECOVERY_BYTES: u64 = 64 * 1024 * 1024;
    let Ok(mut file) = fs::File::open(transcript) else {
        return Vec::new();
    };
    let Ok(cwd) = fs::canonicalize(cwd) else {
        return Vec::new();
    };
    let Some(root) = checkout_of(&cwd) else {
        return Vec::new();
    };
    let mut line = Vec::new();
    let mut reader: Box<dyn BufRead> = if transcript.extension().is_some_and(|e| e == "zstd") {
        let Ok(mut decoder) = zstd::stream::read::Decoder::new(file) else {
            return Vec::new();
        };
        let _ = decoder.window_log_max(27);
        Box::new(std::io::BufReader::new(decoder.take(MAX_RECOVERY_BYTES)))
    } else {
        let len = file.metadata().map(|m| m.len()).unwrap_or(0);
        if len > MAX_RECOVERY_BYTES {
            if file
                .seek(SeekFrom::Start(len - MAX_RECOVERY_BYTES))
                .is_err()
            {
                return Vec::new();
            }
            let mut br = std::io::BufReader::new(file.take(MAX_RECOVERY_BYTES));
            let _ = br.read_until(b'\n', &mut line);
            line.clear();
            Box::new(br)
        } else {
            Box::new(std::io::BufReader::new(file.take(MAX_RECOVERY_BYTES)))
        }
    };
    let mut capture = Capture::default();
    let mut running = HashMap::new();
    let mut dirs = HashMap::new();
    let mut recoveries = Vec::new();
    let needles = [
        "\"CommandExecution\"",
        "\"FileChange\"",
        "\"tool_use\"",
        "\"tool_result\"",
    ]
    .map(memchr::memmem::Finder::new);
    loop {
        line.clear();
        match reader.read_until(b'\n', &mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        if !needles.iter().any(|needle| needle.find(&line).is_some()) {
            continue;
        }
        let mut scan = Scan::default();
        capture.process_line(
            &line,
            &cwd,
            root,
            &mut running,
            &mut dirs,
            &mut scan,
            &mut recoveries,
        );
    }
    recoveries
}

fn same_checkout_file(result_path: Option<&str>, call_path: &str, cwd: &Path, root: &Path) -> bool {
    let Some(fp) = result_path else {
        return false;
    };
    if fp == call_path {
        return true;
    }
    matches!(
        (checkout_file(fp, cwd, root), checkout_file(call_path, cwd, root)),
        (Some(a), Some(b)) if a == b
    )
}

/// The repo-relative path (forward slashes) of an existing file inside `root`, or `None` for anything else: outside the
/// checkout, a hidden folder or file, a control character, a very long path, or a nested repository.
fn checkout_file(path: &str, cwd: &Path, root: &Path) -> Option<String> {
    let path = fs::canonicalize(cwd.join(Path::new(path))).ok()?;
    let file = path.strip_prefix(root).ok()?.to_str()?.replace('\\', "/");
    (file.len() <= 240
        && !file.chars().any(char::is_control)
        && !file.split('/').any(|part| part.starts_with('.'))
        && path.is_file()
        && path.parent().and_then(checkout_of) == Some(root))
    .then_some(file)
}

/// Adds `file` as the newest entry of a list kept to `MAX_FILES` paths, without duplicates; the oldest entry makes room.
pub(crate) fn remember_recent(files: &mut Vec<String>, file: &str) {
    files.retain(|known| known != file);
    if files.len() == MAX_FILES {
        files.remove(0);
    }
    files.push(file.to_owned());
}

/// A shell line that runs `git commit` (`git add . && git commit -m x`, `git -C dir commit`). It reads words only, so a
/// commit that is a no-op or lands in another checkout is not told apart here: the caller asks the repository.
fn mentions_commit(raw: &str) -> bool {
    let mut git = false;
    raw.split_whitespace().any(|word| {
        let word = word.trim_matches(['"', '\'']);
        let stem = Path::new(word).file_stem().and_then(|s| s.to_str());
        git |= stem.is_some_and(|s| s.eq_ignore_ascii_case("git"));
        git && word == "commit"
    })
}

/// Tool calls a transcript row completes: Claude Code `tool_result` parts, Codex command and file-change items.
fn completed_calls(row: &Value) -> u64 {
    if row["type"] == "event_msg" && row["payload"]["type"] == "item_completed" {
        return u64::from(matches!(
            row["payload"]["item"]["type"].as_str(),
            Some("CommandExecution" | "FileChange")
        ));
    }
    if row["type"] != "user" {
        return 0;
    }
    row["message"]["content"].as_array().map_or(0, |parts| {
        parts
            .iter()
            .filter(|part| part["type"] == "tool_result")
            .count() as u64
    })
}

fn checkout_of(path: &Path) -> Option<&Path> {
    path.ancestors().find(|dir| dir.join(".git").exists())
}

fn timestamp(event: &Value) -> Option<i64> {
    let at = time::OffsetDateTime::parse(
        event["timestamp"].as_str()?,
        &time::format_description::well_known::Rfc3339,
    )
    .ok()?;
    i64::try_from(at.unix_timestamp_nanos() / 1_000).ok()
}

fn command_start(item: &Value, completed_at: i64) -> Option<i64> {
    let duration = &item["duration"];
    let secs = duration["secs"].as_i64()?;
    let nanos = duration["nanos"].as_i64()?;
    if secs < 0 || !(0..1_000_000_000).contains(&nanos) {
        return None;
    }
    let micros = secs.checked_mul(1_000_000)?.checked_add(nanos / 1_000)?;
    completed_at.checked_sub(micros)
}

/// Whether `value` is a path that resolves to `cwd`. `dirs` remembers the answer per distinct string for one scan.
fn same_directory(dirs: &mut HashMap<String, bool>, value: &Value, cwd: &Path) -> bool {
    let Some(path) = value.as_str() else {
        return false;
    };
    if let Some(&same) = dirs.get(path) {
        return same;
    }
    let same = fs::canonicalize(path).is_ok_and(|path: PathBuf| path == cwd);
    dirs.insert(path.to_owned(), same);
    same
}

fn test_key(raw: &str) -> Option<String> {
    // A shell batch can exit successfully while one of its tests failed.
    if raw.contains(['&', ';', '|', '<', '>', '$', '`', '\n', '\r', '(', ')']) {
        return None;
    }
    let words = crate::run::split_simple_words(raw)?;
    let command = if words.len() >= 4
        && Path::new(&words[0])
            .file_stem()?
            .eq_ignore_ascii_case("footnote")
        && words[1] == "run"
        && words[2] == "--"
    {
        &words[3..]
    } else {
        &words[..]
    };
    if command.iter().any(|arg| {
        matches!(
            arg.as_str(),
            "--help" | "-h" | "--version" | "--list" | "--collect-only"
        )
    }) {
        return None;
    }
    let family = crate::run::classify_command(command);
    if family == crate::run::CommandFamily::CargoTest
        && crate::run::subcommand_of(command) == Some("nextest")
        && !command.iter().any(|arg| arg == "run")
    {
        return None;
    }
    if !matches!(
        family,
        crate::run::CommandFamily::CargoTest | crate::run::CommandFamily::TestRunner
    ) {
        return None;
    }
    // A list of strings always serializes; were it ever to fail, the run is simply not keyed.
    serde_json::to_vec(command)
        .ok()
        .map(|bytes| footnote_core::hash(&bytes))
}

fn codex_key(item: &Value) -> Option<String> {
    test_key(&codex_raw(item)?)
}

/// The shell line a Codex command item ran.
fn codex_raw(item: &Value) -> Option<String> {
    let command = &item["command"];
    if let Some(raw) = command.as_str() {
        return Some(raw.to_owned());
    }
    let args = command.as_array()?;
    let shell = Path::new(args.first()?.as_str()?).file_stem()?.to_str()?;
    if matches!(
        shell.to_ascii_lowercase().as_str(),
        "pwsh" | "powershell" | "bash" | "sh" | "zsh"
    ) && matches!(
        args.get(args.len().checked_sub(2)?)?.as_str()?,
        "-Command" | "-command" | "-c" | "-lc"
    ) {
        return Some(args.last()?.as_str()?.to_owned());
    }
    let words: Vec<_> = args.iter().map(Value::as_str).collect::<Option<_>>()?;
    Some(words.join(" "))
}

fn codex_status(item: &Value) -> Option<bool> {
    match (item["status"].as_str()?, item["exit_code"].as_i64()?) {
        ("completed", 0) => Some(true),
        ("failed", 1 | 101) => Some(false),
        _ => None,
    }
}

fn claude_action(part: &Value, at: i64) -> Option<Action> {
    let input = &part["input"];
    match part["name"].as_str()? {
        "Bash" | "PowerShell" if input["run_in_background"] != true => {
            let command = input["command"].as_str()?;
            test_key(command)
                .map(|key| Action::Test(key, at))
                .or_else(|| mentions_commit(command).then_some(Action::Commit))
        }
        "Edit" | "Write" => Some(Action::Edit(input["file_path"].as_str()?.to_owned())),
        _ => None,
    }
}

fn claude_status(part: &Value, result: &Value) -> Option<bool> {
    if result["interrupted"] == true || !result["backgroundTaskId"].is_null() {
        return None;
    }
    if part["is_error"] != true {
        return (result["interrupted"] == false && result["stdout"].is_string()).then_some(true);
    }
    fn exit_code(text: &str) -> Option<&str> {
        text.trim_start()
            .strip_prefix("Exit code ")?
            .split_whitespace()
            .next()
    }
    let code = part["content"].as_str().and_then(exit_code).or_else(|| {
        part["content"].as_array()?.iter().find_map(|block| {
            block["type"]
                .as_str()
                .is_none_or(|t| t == "text")
                .then(|| block["text"].as_str())
                .flatten()
                .and_then(exit_code)
        })
    })?;
    matches!(code, "1" | "101").then_some(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn codex_command(cwd: &str, at: &str) -> String {
        json!({"type": "event_msg", "timestamp": at, "payload": {"type": "item_completed", "item": {
            "type": "CommandExecution", "cwd": cwd, "command": "git commit -m x", "status": "completed",
            "exit_code": 0, "duration": {"secs": 1, "nanos": 0}}}})
        .to_string()
            + "\n"
    }

    #[test]
    fn a_directory_is_resolved_once_per_scan_and_equal_however_it_is_written() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(t.path().join("other")).unwrap();
        let cwd = fs::canonicalize(&repo).unwrap();
        let mut dirs = HashMap::new();
        let plain = repo.to_str().unwrap();
        let dotted = format!("{plain}/../repo/");
        for path in [plain, dotted.as_str(), plain] {
            assert!(same_directory(&mut dirs, &json!(path), &cwd), "{path}");
        }
        let other = t.path().join("other");
        assert!(!same_directory(
            &mut dirs,
            &json!(other.to_str().unwrap()),
            &cwd
        ));
        assert!(!same_directory(
            &mut dirs,
            &json!(t.path().join("missing").to_str().unwrap()),
            &cwd
        ));
        assert!(!same_directory(&mut dirs, &Value::Null, &cwd));
        assert!(!same_directory(&mut dirs, &json!(7), &cwd));
        assert_eq!(dirs.len(), 4, "one entry per distinct string");
    }

    #[test]
    fn commands_are_matched_by_cwd_at_line_edges_and_among_other_rows() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::create_dir_all(t.path().join("other")).unwrap();
        let cwd = repo.to_str().unwrap();
        let transcript = t.path().join("t.jsonl");
        let scan_of = |text: String| {
            fs::write(&transcript, "").unwrap();
            let mut capture = Capture::default();
            capture.start(transcript.to_str().unwrap(), cwd);
            fs::write(&transcript, text).unwrap();
            capture.scan(transcript.to_str().unwrap(), cwd)
        };
        let at = "2026-11-24T12:00:00Z";
        let noise = "{\"type\":\"assistant\",\"message\":{\"content\":[]}}\n";
        let elsewhere = t.path().join("other");
        let dotted = format!("{cwd}/../repo");
        let hit = scan_of(format!(
            "{noise}{}{noise}{}\n",
            codex_command(&dotted, at),
            codex_command(cwd, at).trim_end()
        ));
        assert!(hit.commit);
        assert_eq!(hit.steps, 2);
        let miss = scan_of(codex_command(elsewhere.to_str().unwrap(), at));
        assert!(!miss.commit);
        assert_eq!(miss.steps, 1);
    }

    #[test]
    fn claude_status_parses_block_array_tool_result_content() {
        let ok_result = json!({"interrupted": false, "stdout": ""});
        let block_101 = json!({
            "is_error": true,
            "content": [
                {"type": "image", "source": {}},
                {"type": "text", "text": "  Exit code 101\ntest failed"}
            ]
        });
        assert_eq!(claude_status(&block_101, &ok_result), Some(false));

        let block_1 = json!({
            "is_error": true,
            "content": [{"type": "text", "text": "Exit code 1\nassertion failed"}]
        });
        assert_eq!(claude_status(&block_1, &ok_result), Some(false));

        let block_2 = json!({
            "is_error": true,
            "content": [{"type": "text", "text": "Exit code 2\nusage error"}]
        });
        assert_eq!(claude_status(&block_2, &ok_result), None);
    }

    #[test]
    fn w4b_fix_capture_relative_case_path_cross_scan_running_and_zstd_recovery() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let lib = repo.join("src/lib.rs");
        std::fs::write(&lib, "pub fn x() {}\n").unwrap();

        let cwd_str = repo.to_string_lossy().to_string();
        let at = 1_700_000_000_000i64;
        // 1. Cross-scan running + relative/abs path normalization in toolUseResult
        let mut cap = Capture::default();
        let call_line = json!({
            "type": "assistant",
            "cwd": cwd_str,
            "timestamp": "2026-12-18T10:00:00Z",
            "message": {
                "content": [{
                    "type": "tool_use",
                    "id": "edit-1",
                    "name": "Edit",
                    "input": {"file_path": "src/lib.rs"}
                }]
            }
        })
        .to_string();
        let canon_repo = fs::canonicalize(&repo).unwrap();
        let scan1 = cap.events(
            format!("{call_line}\n").as_bytes(),
            &canon_repo,
            &canon_repo,
        );
        assert!(scan1.touched.is_empty());

        let res_line = json!({
            "type": "user",
            "cwd": cwd_str,
            "timestamp": "2026-12-18T10:00:02Z",
            "toolUseResult": {"filePath": lib.to_string_lossy()},
            "message": {
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "edit-1",
                    "is_error": false,
                    "content": "ok"
                }]
            }
        })
        .to_string();
        let scan2 = cap.events(format!("{res_line}\n").as_bytes(), &canon_repo, &canon_repo);
        assert_eq!(
            scan2.touched.len(),
            1,
            "cross-scan Edit tool_use + tool_result with abs/rel path must record touched file"
        );

        // 2. scan_recovery_timestamps on .zstd transcript
        let zstd_path = t.path().join("sess.jsonl.zstd");
        let rec_lines = format!(
            "{}\n{}\n{}\n{}\n{}\n{}\n",
            json!({
                "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:00Z",
                "message": {"content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "cargo test"}}]}
            }),
            json!({
                "type": "user", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:01Z",
                "toolUseResult": {"interrupted": false, "stdout": "FAILED"},
                "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "is_error": true, "content": "Exit code 1"}]}
            }),
            json!({
                "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:02Z",
                "message": {"content": [{"type": "tool_use", "id": "e1", "name": "Edit", "input": {"file_path": "src/lib.rs"}}]}
            }),
            json!({
                "type": "user", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:03Z",
                "toolUseResult": {"filePath": lib.to_string_lossy()},
                "message": {"content": [{"type": "tool_result", "tool_use_id": "e1", "is_error": false, "content": "ok"}]}
            }),
            json!({
                "type": "assistant", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:05Z",
                "message": {"content": [{"type": "tool_use", "id": "t2", "name": "Bash", "input": {"command": "cargo test"}}]}
            }),
            json!({
                "type": "user", "cwd": cwd_str, "timestamp": "2026-12-18T10:00:06Z",
                "toolUseResult": {"interrupted": false, "stdout": "ok"},
                "message": {"content": [{"type": "tool_result", "tool_use_id": "t2", "is_error": false, "content": "ok"}]}
            }),
        );
        let compressed = zstd::encode_all(rec_lines.as_bytes(), 0).unwrap();
        std::fs::write(&zstd_path, compressed).unwrap();
        let recs = scan_recovery_timestamps(&zstd_path, &repo);
        assert_eq!(
            recs.len(),
            1,
            "scan_recovery_timestamps must support .zstd transcripts"
        );
        let _ = at;
    }

    #[test]
    fn negative_fix_capture_matcher_cases_are_not_eligible() {
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("checkout");
        let other = t.path().join("other");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::create_dir_all(other.join("src")).unwrap();
        let file = repo.join("src/fix.rs");
        let outside = other.join("src/outside.rs");
        std::fs::write(&file, "fn fixed() {}").unwrap();
        std::fs::write(&outside, "fn outside() {}").unwrap();
        let cwd = repo.to_string_lossy().to_string();
        let transcript = t.path().join("t.jsonl");

        let item = |payload: Value| json!({"type": "event_msg", "payload": {"type": "item_completed", "item": payload}});
        let codex_run = |dir: &Path, command: &str, exit: i64, status: &str| {
            item(json!({
                "type": "CommandExecution",
                "command": ["pwsh.exe", "-NoProfile", "-Command", command],
                "cwd": dir,
                "status": status,
                "exit_code": exit,
                "aggregated_output": "PRIVATE_FIXTURE_OUTPUT",
                "duration": {"secs": 0, "nanos": 10_000_000},
            }))
        };
        let codex_patch = |path: &Path, status: &str| {
            item(json!({
                "type": "FileChange",
                "status": status,
                "changes": {(path.to_string_lossy()): {"type": "update", "unified_diff": "PRIVATE_FIXTURE_OUTPUT"}},
            }))
        };
        let check = |name: &str, records: &[Value], expected: Option<Vec<&str>>| {
            std::fs::write(&transcript, "").unwrap();
            let mut capture = Capture::default();
            capture.start(transcript.to_str().unwrap(), &cwd);
            let body: String = records
                .iter()
                .enumerate()
                .map(|(step, rec)| {
                    let mut r = rec.clone();
                    r["timestamp"] = json!(format!("2026-11-24T12:00:{step:02}Z"));
                    format!("{r}\n")
                })
                .collect();
            std::fs::write(&transcript, body).unwrap();
            let scan = capture.scan(transcript.to_str().unwrap(), &cwd);
            assert_eq!(
                scan.offer.as_deref(),
                expected
                    .as_ref()
                    .map(|v| v.iter().map(|s| (*s).to_string()).collect::<Vec<_>>())
                    .as_deref(),
                "{name}"
            );
        };

        let failed = codex_run(&repo, "cargo test --locked", 101, "failed");
        let fixed = codex_run(&repo, "cargo test --locked", 0, "completed");
        let patched = codex_patch(&file, "completed");
        let mut parallel = fixed.clone();
        parallel["payload"]["item"]["duration"]["secs"] = json!(2);

        check(
            "codex-parallel",
            &[failed.clone(), patched.clone(), parallel],
            None,
        );
        check(
            "codex-other-checkout",
            &[
                codex_run(&other, "cargo test --locked", 101, "failed"),
                patched.clone(),
                fixed.clone(),
            ],
            None,
        );
        check(
            "codex-external-edit",
            &[
                failed.clone(),
                codex_patch(&outside, "completed"),
                fixed.clone(),
            ],
            None,
        );
        check("codex-unchanged", &[failed.clone(), fixed.clone()], None);
        check(
            "codex-wrong-test",
            &[
                failed.clone(),
                patched.clone(),
                codex_run(&repo, "cargo test other", 0, "completed"),
            ],
            None,
        );
        check(
            "codex-broken-edit",
            &[failed.clone(), codex_patch(&file, "failed"), fixed.clone()],
            None,
        );
        check(
            "codex-batch",
            &[
                codex_run(&repo, "cargo test; git status", 1, "failed"),
                patched.clone(),
                fixed.clone(),
            ],
            None,
        );
        check(
            "codex-interrupted",
            &[
                codex_run(&repo, "cargo test --locked", 1, "cancelled"),
                patched,
                fixed,
            ],
            None,
        );

        let tool = |id: &str, name: &str, args: Value| json!({"type": "assistant", "cwd": repo, "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": args}]}});
        let result = |id: &str, error: bool, content: &str, fields: Value| {
            json!({
                "type": "user",
                "message": {"content": [{"type": "tool_result", "tool_use_id": id, "is_error": error, "content": content}]},
                "toolUseResult": fields,
            })
        };
        let claude = vec![
            tool("red", "Bash", json!({"command": "pytest -q tests"})),
            result(
                "red",
                true,
                "Exit code 1\nPRIVATE_FIXTURE_OUTPUT",
                Value::Null,
            ),
            tool("edit", "Edit", json!({"file_path": file})),
            result(
                "edit",
                false,
                "PRIVATE_FIXTURE_OUTPUT",
                json!({"filePath": file}),
            ),
            tool(
                "green",
                "Bash",
                json!({"command": "footnote run -- pytest -q tests"}),
            ),
        ];
        check("claude-incomplete", &claude, None);
    }
}
