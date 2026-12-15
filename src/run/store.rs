use super::*;

/// Fail-closed detector for secrets/credentials. Any match prevents persisting raw output to disk.
#[must_use]
pub fn contains_secrets(text: &str) -> bool {
    // One `RegexSet` scans the text once for all patterns. A pattern that fails to compile makes the set
    // fail to build, and then every text counts as secret (fail closed).
    static PATTERNS: OnceLock<Option<RegexSet>> = OnceLock::new();
    let set = PATTERNS.get_or_init(|| {
        RegexSet::new([
            r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
            r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
            r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b",
            r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
            r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
            r"(?i)\bAuthorization\s*:\s*(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}",
            r"[a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]{1,64}:[^/\s@]{6,}@[^\s/]+",
            // Names that merely contain a keyword (AWS_SECRET_ACCESS_KEY, GITLAB_TOKEN); an optional
            // closing quote lets JSON `"password": "..."` match.
            r"(?i)(?:password|passwd|secret|token|credential|api[_-]?key|private[_-]?key)[A-Za-z0-9_-]*['\x22]?\s*[:=]\s*['\x22]?[A-Za-z0-9_/+.-]{8,}",
            r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
            r"\bglpat-[A-Za-z0-9_-]{20,}",
            r"\bxox[bpas]-[A-Za-z0-9-]{10,}",
            r"\bAIza[0-9A-Za-z_-]{30,}",
            r"\bnpm_[A-Za-z0-9]{36}\b",
            r"\b[spr]k_(?:live|test)_[A-Za-z0-9]{16,}",
        ])
        .ok()
    });
    set.as_ref().is_none_or(|set| set.is_match(text))
}

pub(super) fn outputs_dir() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("outputs");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir)
}

pub(super) fn generate_handle_id(total_bytes: usize, head_sample: &[u8]) -> String {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seed = format!("{now}:{}:{total_bytes}", std::process::id());
    let mut hash_input = seed.into_bytes();
    hash_input.extend_from_slice(&head_sample[..head_sample.len().min(4096)]);
    let digest = footnote_core::hash(&hash_input);
    format!("h-{}", &digest[..12])
}

pub(crate) fn store_raw_output(raw: &str) -> Result<String> {
    let dir = outputs_dir()?;
    prune_handles(&dir);
    let id = generate_handle_id(raw.len(), raw.as_bytes());
    let target = dir.join(format!("{id}.txt"));
    let tmp = dir.join(format!(".{id}.{}.tmp", std::process::id()));
    fs::write(&tmp, raw.as_bytes()).with_context(|| format!("write {}", tmp.display()))?;
    fs::rename(&tmp, &target).with_context(|| format!("persist {}", target.display()))?;
    Ok(id)
}

/// Streaming spool file in `outputs_dir` that persists to an `h-xxxx` handle on `finish()`,
/// or cleans up its temporary file if dropped/aborted.
pub(super) struct SpoolFile {
    dir: PathBuf,
    tmp_path: PathBuf,
    writer: Option<std::io::BufWriter<fs::File>>,
    total_bytes: usize,
    head_sample: Vec<u8>,
}

impl SpoolFile {
    pub(super) fn create(dir: PathBuf) -> Result<Self> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let tmp_path = dir.join(format!(".spool-{}-{now}.tmp", std::process::id()));
        let file = fs::File::create(&tmp_path)
            .with_context(|| format!("create {}", tmp_path.display()))?;
        Ok(Self {
            dir,
            tmp_path,
            writer: Some(std::io::BufWriter::new(file)),
            total_bytes: 0,
            head_sample: Vec::new(),
        })
    }

    pub(super) fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.head_sample.len() < 4096 {
            let take = (4096 - self.head_sample.len()).min(bytes.len());
            self.head_sample.extend_from_slice(&bytes[..take]);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if let Some(writer) = self.writer.as_mut() {
            writer.write_all(bytes)?;
        }
        Ok(())
    }

    pub(super) fn finish(mut self) -> Result<String> {
        if let Some(mut writer) = self.writer.take() {
            writer
                .flush()
                .with_context(|| format!("flush {}", self.tmp_path.display()))?;
        }
        prune_handles(&self.dir);
        let id = generate_handle_id(self.total_bytes, &self.head_sample);
        let target = self.dir.join(format!("{id}.txt"));
        fs::rename(&self.tmp_path, &target)
            .with_context(|| format!("persist {}", target.display()))?;
        Ok(id)
    }
}

impl Drop for SpoolFile {
    fn drop(&mut self) {
        self.writer.take();
        if self.tmp_path.exists() {
            let _ = fs::remove_file(&self.tmp_path);
        }
    }
}

pub(super) fn remove_handle(id: &str) {
    if let Ok(dir) = outputs_dir() {
        let _ = fs::remove_file(dir.join(format!("{id}.txt")));
    }
}

pub(super) fn prune_handles(dir: &Path) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(Duration::from_secs(HANDLE_TTL_SECS))
        .unwrap_or(UNIX_EPOCH);
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("txt") {
            continue;
        }
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(UNIX_EPOCH);
        if mtime < cutoff {
            let _ = fs::remove_file(&path);
        } else {
            entries.push((mtime, path));
        }
    }
    if entries.len() > MAX_HANDLES {
        entries.sort_by_key(|(t, _)| *t);
        for (_, path) in &entries[..entries.len() - MAX_HANDLES] {
            let _ = fs::remove_file(path);
        }
    }
}

pub(super) fn validate_handle_id(id: &str) -> Result<()> {
    let valid = (3..=32).contains(&id.len())
        && id.starts_with("h-")
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-');
    if !valid {
        bail!("invalid output handle id `{id}` (expected `h-<hex>`)");
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub struct OutputQuery {
    pub id: String,
    pub grep: Option<String>,
    pub head: Option<usize>,
    pub tail: Option<usize>,
    pub lines: Option<String>,
    /// Search by error block, newest first (`--search`, #644); excludes the four slicing options above.
    pub search: Option<String>,
    /// Read `search` as a regular expression instead of a plain substring.
    pub regex: bool,
    /// Result blocks to skip, to read the next page of a search.
    pub skip: usize,
}

/// Read or search a stored full output handle (`footnote output <id>`).
pub fn output_cli(q: &OutputQuery) -> Result<Value> {
    validate_handle_id(&q.id)?;
    let path = outputs_dir()?.join(format!("{}.txt", q.id));
    if !path.is_file() {
        bail!(
            "output handle `{}` not found (expired, pruned, or not stored)",
            q.id
        );
    }
    if let Some(pat) = &q.search {
        let matcher = crate::run_search::Matcher::new(pat, q.regex)?;
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64) {
            bail!(
                "output handle `{}` is over the 8 MiB store cap; use --grep with --tail",
                q.id
            );
        }
        let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
        let out = crate::run_search::search(&q.id, &text, &matcher, q.skip)?;
        log_lean_retrieve(&q.id, out["content"].as_str().map_or(0, str::len));
        return Ok(out);
    }
    let text = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    let all_lines: Vec<&str> = text.lines().collect();
    let total_lines = all_lines.len();

    let mut selected: Vec<(usize, &str)> = all_lines
        .iter()
        .enumerate()
        .map(|(i, l)| (i + 1, *l))
        .collect();

    if let Some(range) = &q.lines {
        let (a, b) = parse_line_range(range)?;
        selected.retain(|(ln, _)| *ln >= a && *ln <= b);
    }

    if let Some(pat) = &q.grep {
        if let Ok(re) = Regex::new(pat) {
            selected.retain(|(_, l)| re.is_match(l));
        } else {
            let needle = pat.to_ascii_lowercase();
            selected.retain(|(_, l)| l.to_ascii_lowercase().contains(&needle));
        }
    }

    if let Some(n) = q.head {
        selected.truncate(n);
    } else if let Some(n) = q.tail
        && selected.len() > n
    {
        selected = selected.split_off(selected.len() - n);
    }

    let rendered = selected
        .iter()
        .map(|(ln, l)| format!("{ln}: {l}"))
        .collect::<Vec<_>>()
        .join("\n");

    log_lean_retrieve(&q.id, rendered.len());

    Ok(json!({
        "id": q.id,
        "total_lines": total_lines,
        "returned_lines": selected.len(),
        "content": rendered,
    }))
}

pub(super) fn parse_line_range(spec: &str) -> Result<(usize, usize)> {
    let (a, b) = spec
        .split_once(':')
        .or_else(|| spec.split_once('-'))
        .with_context(|| format!("invalid --lines range `{spec}` (expected start:end)"))?;
    let start: usize = a.trim().parse().context("invalid start line")?;
    let end: usize = b.trim().parse().context("invalid end line")?;
    if start == 0 || end < start {
        bail!("invalid --lines range `{spec}` (1-based start <= end required)");
    }
    Ok((start, end))
}

pub(super) fn log_lean_run(
    family: CommandFamily,
    before: usize,
    after: usize,
    handle: Option<&str>,
    exit_code: i32,
) {
    let row = json!({
        "t": footnote_core::now_ms(),
        "tool": "run",
        "family": family.as_str(),
        "before": before,
        "after": after,
        "stored": handle.is_some(),
        "handle": handle,
        "exit_code": exit_code,
    });
    crate::usage::append_lean_log(&row);
}

pub(super) fn log_lean_retrieve(handle: &str, returned_bytes: usize) {
    let row = json!({
        "t": footnote_core::now_ms(),
        "tool": "output",
        "handle": handle,
        "miss": true,
        "before": 0,
        "after": returned_bytes,
    });
    crate::usage::append_lean_log(&row);
}
