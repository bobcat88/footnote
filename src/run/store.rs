use super::*;

/// Fail-closed detector for secrets/credentials. Any match prevents persisting raw output to disk.
#[must_use]
pub fn contains_secrets(text: &str) -> bool {
    // One `RegexSet` scans the text once for all patterns. A pattern that fails to compile makes the set
    // fail to build, and then every text counts as secret (fail closed).
    static PATTERNS: OnceLock<Option<RegexSet>> = OnceLock::new();
    let set = PATTERNS.get_or_init(|| {
        let cli = CLI_SECRET_RULES
            .iter()
            .map(|(header, flag)| format!(r"{header}[^\r\n;|&]*[^\S\r\n]{flag}"));
        RegexSet::new(SECRET_PATTERNS.iter().map(|p| (*p).to_string()).chain(cli)).ok()
    });
    set.as_ref().is_none_or(|set| set.is_match(text))
}

const SECRET_PATTERNS: &[&str] = &[
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----",
    r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b",
    r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9]{20,}\b",
    r"\bgithub_pat_[A-Za-z0-9_]{20,}\b",
    r"\bsk-(?:ant-|proj-|live-|test-)?[A-Za-z0-9_-]{20,}\b",
    r"(?i)\bAuthorization\s*:\s*(?:Bearer|Basic)\s+[A-Za-z0-9._~+/=-]{8,}",
    r"[a-zA-Z][a-zA-Z0-9+.-]*://[^/\s:@]{1,64}:[^/\s@]{6,}@[^\s/]+",
    // Names that merely contain a keyword (AWS_SECRET_ACCESS_KEY, GITLAB_TOKEN); an optional
    // closing quote lets JSON `"password": "..."` match.
    r"(?i)(?:password|passwd|secret|token|credential|api[_-]?key|private[_-]?key)[A-Za-z0-9_-]*['\x22]?\s*(?::=|=>|[:=])\s*['\x22]?[A-Za-z0-9_/+.-]{8,}",
    // Basic auth user:pass flags (-u user:pass, -uuser:pass, --user user:pass, --user=user:pass).
    r"(?:^|[\s;|&(])(?:-u\s*|--user(?:=|\s+))['\x22]?[^:\s'\x22/\\=]{1,64}:[^\s'\x22/\\]",
    // Query-string credentials (?key=..., &api_key=..., ?token=..., etc.).
    r"(?i)[?&](?:api[_-]?key|key|token|access[_-]?token|secret)=[A-Za-z0-9_/+.~-]{8,}",
    r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b",
    r"\bglpat-[A-Za-z0-9_-]{20,}",
    r"\bxox[bpas]-[A-Za-z0-9-]{10,}",
    r"\bAIza[0-9A-Za-z_-]{30,}",
    r"\bnpm_[A-Za-z0-9]{36}\b",
    r"\b[spr]k_(?:live|test)_[A-Za-z0-9]{16,}",
];

/// CLI password flags as `(command header, flag and value)`. Short flags stay case-sensitive so `mysql -P3306` does not
/// false-positive, and `mysql -p` needs an attached value so a bare interactive `mysql -p` is not flagged. The batch
/// scan matches `header … <blank> flag` on one line; the streaming scan finds the header and the flag separately
/// (`cli_header_flags`, `cli_flag_matches`), and the table index is the bit it tracks.
const CLI_SECRET_RULES: [(&str, &str); 4] = [
    (
        r"\b(?:mysql|mysqldump|mariadb)\b",
        r"(?:-p['\x22]?[^\s;|&'\x22]+|--password(?:=|\s+)['\x22]?[^\s;|&'\x22]+)",
    ),
    (r"\bsshpass\b", r"-p\s*['\x22]?[^\s;|&'\x22]+"),
    (
        r"\bredis-cli\b",
        r"(?:-a\s*|--pass(?:=|\s+))['\x22]?[^\s;|&'\x22]+",
    ),
    (
        r"\bdocker\s+login\b",
        r"(?:-p\s*|--password(?:=|\s+))['\x22]?[^\s;|&'\x22]+",
    ),
];

const STREAM_SECRET_COLLAPSED_CAP: usize = 512;

/// Bit positions match `CLI_SECRET_RULES` and `cli_flag_matches`.
fn cli_header_flags(segment: &str) -> u8 {
    static HEADERS: OnceLock<Option<RegexSet>> = OnceLock::new();
    let set = HEADERS
        .get_or_init(|| RegexSet::new(CLI_SECRET_RULES.iter().map(|(header, _)| *header)).ok());
    let Some(set) = set.as_ref() else {
        return 0;
    };
    let mut flags = 0u8;
    for idx in set.matches(segment) {
        flags |= 1u8 << idx;
    }
    flags
}

fn cli_flag_matches(flags: u8, segment: &str) -> bool {
    if flags == 0 {
        return false;
    }
    static FLAGS: OnceLock<Option<RegexSet>> = OnceLock::new();
    let set = FLAGS.get_or_init(|| {
        RegexSet::new(
            CLI_SECRET_RULES
                .iter()
                .map(|(_, flag)| format!(r"\s{flag}")),
        )
        .ok()
    });
    let Some(set) = set.as_ref() else {
        return true;
    };
    set.matches(segment)
        .into_iter()
        .any(|idx| (flags & (1u8 << idx)) != 0)
}

/// Bounded O(1) streaming secret scanner that collapses consecutive whitespace
/// (preserving newlines so line-scoped CLI rules do not cross lines) and tracks
/// active CLI command prefixes across drained segment text.
#[derive(Default)]
pub(super) struct SecretStreamScanner {
    collapsed: String,
    utf8_carry: [u8; 3],
    utf8_carry_len: u8,
    active_cli: u8,
}

impl SecretStreamScanner {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn clear(&mut self) {
        self.collapsed.clear();
        self.utf8_carry_len = 0;
        self.active_cli = 0;
    }

    /// Feed `chunk` into the collapsed streaming window; returns `true` on match.
    pub(super) fn push_and_check(&mut self, chunk: &[u8]) -> bool {
        if chunk.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut rest = chunk;

        // Complete any partial UTF-8 sequence carried from the previous chunk.
        while self.utf8_carry_len > 0 && !rest.is_empty() {
            let carry_len = self.utf8_carry_len as usize;
            let take = rest.len().min(4 - carry_len);
            let mut buf = [0u8; 4];
            buf[..carry_len].copy_from_slice(&self.utf8_carry[..carry_len]);
            buf[carry_len..carry_len + take].copy_from_slice(&rest[..take]);
            let total = carry_len + take;
            match std::str::from_utf8(&buf[..total]) {
                Ok(s) => {
                    self.utf8_carry_len = 0;
                    rest = &rest[take..];
                    if self.push_str(s, &mut changed) {
                        return true;
                    }
                }
                Err(e) if e.error_len().is_none() => {
                    let valid = e.valid_up_to();
                    if valid > 0
                        && let Ok(s) = std::str::from_utf8(&buf[..valid])
                        && self.push_str(s, &mut changed)
                    {
                        return true;
                    }
                    let rem = &buf[valid..total];
                    self.utf8_carry[..rem.len()].copy_from_slice(rem);
                    self.utf8_carry_len = rem.len() as u8;
                    rest = &rest[take..];
                }
                Err(e) => {
                    let valid = e.valid_up_to();
                    if valid > 0
                        && let Ok(s) = std::str::from_utf8(&buf[..valid])
                        && self.push_str(s, &mut changed)
                    {
                        return true;
                    }
                    if self.push_char('\u{FFFD}', &mut changed) {
                        return true;
                    }
                    let consumed = valid + e.error_len().unwrap_or(1);
                    if consumed >= carry_len {
                        self.utf8_carry_len = 0;
                        rest = &rest[consumed - carry_len..];
                    } else {
                        self.utf8_carry.copy_within(consumed..carry_len, 0);
                        self.utf8_carry_len = (carry_len - consumed) as u8;
                    }
                }
            }
        }

        let mut chunks = rest.utf8_chunks().peekable();
        while let Some(utf8_chunk) = chunks.next() {
            if !utf8_chunk.valid().is_empty() && self.push_str(utf8_chunk.valid(), &mut changed) {
                return true;
            }
            let invalid = utf8_chunk.invalid();
            if !invalid.is_empty() {
                if chunks.peek().is_none()
                    && invalid.len() <= 3
                    && std::str::from_utf8(invalid)
                        .err()
                        .is_some_and(|e| e.error_len().is_none())
                {
                    self.utf8_carry[..invalid.len()].copy_from_slice(invalid);
                    self.utf8_carry_len = invalid.len() as u8;
                } else if self.push_char('\u{FFFD}', &mut changed) {
                    return true;
                }
            }
        }

        changed && self.check_current_buffer()
    }

    fn push_str(&mut self, s: &str, changed: &mut bool) -> bool {
        for c in s.chars() {
            if self.push_char(c, changed) {
                return true;
            }
        }
        false
    }

    fn push_char(&mut self, c: char, changed: &mut bool) -> bool {
        if c.is_whitespace() {
            let is_nl = c == '\n' || c == '\r';
            if is_nl {
                if self.check_segment_cli_and_reset() {
                    return true;
                }
                if self.collapsed.ends_with(' ') {
                    self.collapsed.pop();
                    self.collapsed.push('\n');
                    *changed = true;
                } else if !self.collapsed.ends_with('\n') {
                    self.collapsed.push('\n');
                    *changed = true;
                }
            } else if !self.collapsed.ends_with([' ', '\n']) {
                self.collapsed.push(' ');
                *changed = true;
            }
        } else if matches!(c, ';' | '|' | '&') {
            if self.check_segment_cli_and_reset() {
                return true;
            }
            self.collapsed.push(c);
            *changed = true;
        } else {
            self.collapsed.push(c);
            *changed = true;
        }

        if self.collapsed.len() >= STREAM_SECRET_COLLAPSED_CAP * 2 {
            if self.check_current_buffer() {
                return true;
            }
            let drop_n = self
                .collapsed
                .ceil_char_boundary(self.collapsed.len() - STREAM_SECRET_COLLAPSED_CAP);
            self.record_drained_cli(drop_n);
            self.collapsed.drain(..drop_n);
        }
        false
    }

    fn check_current_buffer(&self) -> bool {
        if contains_secrets(&self.collapsed) {
            return true;
        }
        // Only apply drained CLI state when no segment delimiter sits inside `self.collapsed`.
        self.active_cli != 0
            && !self.collapsed.contains(['\r', '\n', ';', '|', '&'])
            && cli_flag_matches(self.active_cli, &self.collapsed)
    }

    fn check_segment_cli_and_reset(&mut self) -> bool {
        let hit = self.active_cli != 0
            && !self.collapsed.contains(['\r', '\n', ';', '|', '&'])
            && cli_flag_matches(self.active_cli, &self.collapsed);
        self.active_cli = 0;
        hit
    }

    fn record_drained_cli(&mut self, drop_n: usize) {
        let prefix = &self.collapsed[..drop_n];
        let seg_start = if let Some(pos) = prefix.rfind(['\r', '\n', ';', '|', '&']) {
            self.active_cli = 0;
            pos + 1
        } else {
            0
        };
        let end = self.collapsed[drop_n..]
            .find(['\r', '\n', ';', '|', '&'])
            .map_or(self.collapsed.len(), |i| drop_n + i);
        // Extend slightly past `drop_n` (up to the next delimiter) so a header straddling the cut isn't missed.
        let ext = self.collapsed.ceil_char_boundary((drop_n + 16).min(end));
        self.active_cli |= cli_header_flags(&self.collapsed[seg_start..ext]);
    }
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

/// Truncation notice appended to a spooled output file once it hits `max_bytes`.
pub(super) const SPOOL_TRUNCATION_MARKER: &[u8] = b"\n[... spool truncated at 64 MiB limit ...]\n";

/// Keep JSON-encoded `output_cli_in` responses safely below the CLI's 256,000-byte limit.
const MAX_OUTPUT_CONTENT_WIRE_BYTES: usize = 240_000;

/// Streaming spool file in `outputs_dir` that persists to an `h-xxxx` handle on `finish()`,
/// or cleans up its temporary file if dropped/aborted.
pub(super) struct SpoolFile {
    dir: PathBuf,
    tmp_path: PathBuf,
    writer: Option<std::io::BufWriter<fs::File>>,
    total_bytes: usize,
    written_bytes: usize,
    max_bytes: usize,
    truncated: bool,
    head_sample: Vec<u8>,
}

impl SpoolFile {
    pub(super) fn create(dir: PathBuf) -> Result<Self> {
        Self::create_with_cap(dir, MAX_SPOOL_FILE_BYTES)
    }

    pub(super) fn create_with_cap(dir: PathBuf, max_bytes: usize) -> Result<Self> {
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
            written_bytes: 0,
            max_bytes,
            truncated: false,
            head_sample: Vec::new(),
        })
    }

    pub(super) fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        if self.head_sample.len() < 4096 {
            let take = (4096 - self.head_sample.len()).min(bytes.len());
            self.head_sample.extend_from_slice(&bytes[..take]);
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes.len());
        if self.truncated {
            return Ok(());
        }
        if let Some(writer) = self.writer.as_mut() {
            let remaining = self.max_bytes.saturating_sub(self.written_bytes);
            if bytes.len() <= remaining {
                writer.write_all(bytes)?;
                self.written_bytes = self.written_bytes.saturating_add(bytes.len());
            } else {
                if remaining > 0 {
                    writer.write_all(&bytes[..remaining])?;
                    self.written_bytes = self.written_bytes.saturating_add(remaining);
                }
                writer.write_all(SPOOL_TRUNCATION_MARKER)?;
                self.written_bytes = self
                    .written_bytes
                    .saturating_add(SPOOL_TRUNCATION_MARKER.len());
                self.truncated = true;
            }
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
    prune_dir_ttl_and_count(dir, &["txt", "tmp"], "txt", HANDLE_TTL_SECS, MAX_HANDLES);
    prune_dir_total_bytes(dir, "txt", MAX_STORE_TOTAL_BYTES);
}

/// Delete the oldest files in `dir` with extension `count_ext` until their total size is at most `max_bytes`.
pub(super) fn prune_dir_total_bytes(dir: &Path, count_ext: &str, max_bytes: u64) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<(SystemTime, u64, PathBuf)> = Vec::new();
    let mut total: u64 = 0;
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some(count_ext) {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let len = meta.len();
        let mtime = meta.modified().unwrap_or(UNIX_EPOCH);
        total = total.saturating_add(len);
        entries.push((mtime, len, path));
    }
    if total <= max_bytes {
        return;
    }
    entries.sort_by_key(|(t, _, _)| *t);
    for (_, len, path) in entries {
        if total <= max_bytes {
            break;
        }
        if fs::remove_file(&path).is_ok() {
            total = total.saturating_sub(len);
        }
    }
}

/// Modification time of a directory entry, or the epoch when it cannot be read.
pub(super) fn entry_mtime(entry: &fs::DirEntry) -> SystemTime {
    entry
        .metadata()
        .and_then(|m| m.modified())
        .unwrap_or(UNIX_EPOCH)
}

/// The instant before which a file counts as expired under a `ttl_secs` lifetime.
pub(super) fn ttl_cutoff(ttl_secs: u64) -> SystemTime {
    SystemTime::now()
        .checked_sub(Duration::from_secs(ttl_secs))
        .unwrap_or(UNIX_EPOCH)
}

/// Delete the files of `dir` with one of `ttl_exts` that are older than `ttl_secs`, then the oldest surviving `count_ext`
/// files beyond `max_files`. Shared by the raw-output handle store and the re-read cache.
pub(super) fn prune_dir_ttl_and_count(
    dir: &Path,
    ttl_exts: &[&str],
    count_ext: &str,
    ttl_secs: u64,
    max_files: usize,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    let cutoff = ttl_cutoff(ttl_secs);
    let mut entries: Vec<(SystemTime, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        let Some(ext) = path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|ext| ttl_exts.contains(ext))
        else {
            continue;
        };
        let mtime = entry_mtime(&entry);
        if mtime < cutoff {
            let _ = fs::remove_file(&path);
        } else if ext == count_ext {
            entries.push((mtime, path));
        }
    }
    if entries.len() > max_files {
        entries.sort_by_key(|(t, _)| *t);
        for (_, path) in &entries[..entries.len() - max_files] {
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

pub(super) fn resolve_handle_id(dir: &Path, spec: &str) -> Result<String> {
    if spec == "last" || spec == "prev" {
        let mut handles: Vec<(SystemTime, String)> = Vec::new();
        if let Ok(rd) = fs::read_dir(dir) {
            for entry in rd.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("txt") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !stem.starts_with("h-") {
                    continue;
                }
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(UNIX_EPOCH);
                handles.push((mtime, stem.to_string()));
            }
        }
        handles.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
        let idx = if spec == "last" { 0 } else { 1 };
        return handles
            .get(idx)
            .map(|(_, id)| id.clone())
            .with_context(|| format!("not enough stored output handles to resolve `{spec}`"));
    }
    validate_handle_id(spec)?;
    Ok(spec.to_string())
}

#[derive(Debug, Clone)]
pub struct OutputQuery {
    pub id: Option<String>,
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
    /// Compare two stored handles (`--diff <h1|prev> <h2|last>`).
    pub diff: Option<(String, String)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffOp<'a> {
    Equal(&'a str),
    Remove(&'a str),
    Add(&'a str),
}

/// Compute a compact unified diff between two stored output texts.
pub(super) fn unified_diff(
    id1: &str,
    text1: &str,
    id2: &str,
    text2: &str,
) -> (String, usize, usize) {
    let a: Vec<&str> = text1.lines().collect();
    let b: Vec<&str> = text2.lines().collect();
    if a == b {
        return (format!("identical ({} lines)", a.len()), 0, 0);
    }

    let prefix = a.iter().zip(b.iter()).take_while(|(x, y)| x == y).count();
    let a_rem = &a[prefix..];
    let b_rem = &b[prefix..];
    let suffix = a_rem
        .iter()
        .rev()
        .zip(b_rem.iter().rev())
        .take_while(|(x, y)| x == y)
        .count();

    let mid_a = &a_rem[..a_rem.len().saturating_sub(suffix)];
    let mid_b = &b_rem[..b_rem.len().saturating_sub(suffix)];

    let mut ops: Vec<DiffOp<'_>> = Vec::with_capacity(a.len() + b.len());
    for line in &a[..prefix] {
        ops.push(DiffOp::Equal(line));
    }

    if mid_a.len().saturating_mul(mid_b.len()) <= 250_000 {
        let n = mid_a.len();
        let m = mid_b.len();
        let mut dp = vec![0usize; (n + 1) * (m + 1)];
        let stride = m + 1;
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                dp[i * stride + j] = if mid_a[i] == mid_b[j] {
                    dp[(i + 1) * stride + (j + 1)].saturating_add(1)
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < n && j < m {
            if mid_a[i] == mid_b[j] {
                ops.push(DiffOp::Equal(mid_a[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                ops.push(DiffOp::Remove(mid_a[i]));
                i += 1;
            } else {
                ops.push(DiffOp::Add(mid_b[j]));
                j += 1;
            }
        }
        while i < n {
            ops.push(DiffOp::Remove(mid_a[i]));
            i += 1;
        }
        while j < m {
            ops.push(DiffOp::Add(mid_b[j]));
            j += 1;
        }
    } else {
        for line in mid_a {
            ops.push(DiffOp::Remove(line));
        }
        for line in mid_b {
            ops.push(DiffOp::Add(line));
        }
    }

    for line in &a[a.len().saturating_sub(suffix)..] {
        ops.push(DiffOp::Equal(line));
    }

    let mut added = 0usize;
    let mut removed = 0usize;
    for op in &ops {
        match op {
            DiffOp::Add(_) => added = added.saturating_add(1),
            DiffOp::Remove(_) => removed = removed.saturating_add(1),
            DiffOp::Equal(_) => {}
        }
    }

    const CTX: usize = 2;
    let mut out = format!(
        "--- {id1} ({} lines)\n+++ {id2} ({} lines)\n",
        a.len(),
        b.len()
    );
    let mut idx = 0usize;
    let mut line_a = 1usize;
    let mut line_b = 1usize;
    while idx < ops.len() {
        if matches!(ops[idx], DiffOp::Equal(_)) {
            idx += 1;
            line_a += 1;
            line_b += 1;
            continue;
        }
        let hunk_start = idx.saturating_sub(CTX);
        let ctx_before = idx - hunk_start;
        let hunk_a_start = line_a.saturating_sub(ctx_before);
        let hunk_b_start = line_b.saturating_sub(ctx_before);

        let mut hunk_end = idx;
        let mut last_change = idx;
        while hunk_end < ops.len() {
            if !matches!(ops[hunk_end], DiffOp::Equal(_)) {
                last_change = hunk_end;
            } else if hunk_end.saturating_sub(last_change) > CTX * 2 {
                break;
            }
            hunk_end += 1;
        }
        hunk_end = (last_change + CTX + 1).min(ops.len());

        let mut hunk_a_len = 0usize;
        let mut hunk_b_len = 0usize;
        let mut body = String::new();
        for op in &ops[hunk_start..hunk_end] {
            match op {
                DiffOp::Equal(l) => {
                    hunk_a_len += 1;
                    hunk_b_len += 1;
                    body.push(' ');
                    body.push_str(l);
                    body.push('\n');
                }
                DiffOp::Remove(l) => {
                    hunk_a_len += 1;
                    body.push('-');
                    body.push_str(l);
                    body.push('\n');
                }
                DiffOp::Add(l) => {
                    hunk_b_len += 1;
                    body.push('+');
                    body.push_str(l);
                    body.push('\n');
                }
            }
        }
        out.push_str(&format!(
            "@@ -{hunk_a_start},{hunk_a_len} +{hunk_b_start},{hunk_b_len} @@\n{body}"
        ));

        for op in &ops[idx..hunk_end] {
            match op {
                DiffOp::Equal(_) => {
                    line_a += 1;
                    line_b += 1;
                }
                DiffOp::Remove(_) => line_a += 1,
                DiffOp::Add(_) => line_b += 1,
            }
        }
        idx = hunk_end;
    }

    (out.trim_end_matches('\n').to_string(), added, removed)
}

/// Read, diff, or search a stored full output handle (`footnote output <id>`).
pub fn output_cli(q: &OutputQuery) -> Result<Value> {
    let dir = outputs_dir()?;
    output_cli_in(&dir, q)
}

fn truncate_to_wire_budget(text: &str, max_wire: usize) -> &str {
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let w = wire_len_of(ch);
        if used.saturating_add(w) > max_wire {
            break;
        }
        used = used.saturating_add(w);
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

fn read_lossy_file(path: &Path) -> Result<String> {
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

pub(super) fn output_cli_in(dir: &Path, q: &OutputQuery) -> Result<Value> {
    use std::collections::VecDeque;
    use std::io::{BufRead, BufReader};

    if let Some((first_spec, second_spec)) = &q.diff {
        let id1 = resolve_handle_id(dir, first_spec)?;
        let id2 = resolve_handle_id(dir, second_spec)?;
        let path1 = dir.join(format!("{id1}.txt"));
        let path2 = dir.join(format!("{id2}.txt"));
        if !path1.is_file() {
            bail!("output handle `{id1}` not found (expired, pruned, or not stored)");
        }
        if !path2.is_file() {
            bail!("output handle `{id2}` not found (expired, pruned, or not stored)");
        }
        if fs::metadata(&path1).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64) {
            bail!("output handle `{id1}` is over the 8 MiB diff cap; use --grep or --tail instead");
        }
        if fs::metadata(&path2).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64) {
            bail!("output handle `{id2}` is over the 8 MiB diff cap; use --grep or --tail instead");
        }
        let text1 = read_lossy_file(&path1)?;
        let text2 = read_lossy_file(&path2)?;
        let (mut diff_text, added, removed) = unified_diff(&id1, &text1, &id2, &text2);
        let mut truncated = false;
        if json_wire_len(&diff_text) > MAX_OUTPUT_CONTENT_WIRE_BYTES {
            let notice = "\n[... diff truncated to fit 256k response limit ...]";
            let budget = MAX_OUTPUT_CONTENT_WIRE_BYTES.saturating_sub(json_wire_len(notice));
            let cut = truncate_to_wire_budget(&diff_text, budget);
            diff_text = format!("{cut}{notice}");
            truncated = true;
        }
        log_lean_retrieve(&id2, diff_text.len());
        let mut out = json!({
            "first": id1,
            "second": id2,
            "identical": added == 0 && removed == 0,
            "added": added,
            "removed": removed,
            "diff": diff_text,
        });
        if truncated {
            out["truncated"] = json!(true);
        }
        return Ok(out);
    }

    let raw_id = q.id.as_deref().context("missing output handle id")?;
    let id = resolve_handle_id(dir, raw_id)?;
    let path = dir.join(format!("{id}.txt"));
    if !path.is_file() {
        bail!("output handle `{id}` not found (expired, pruned, or not stored)");
    }
    if let Some(pat) = &q.search {
        let matcher = crate::run_search::Matcher::new(pat, q.regex)?;
        if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64) {
            bail!("output handle `{id}` is over the 8 MiB store cap; use --grep with --tail");
        }
        let text = read_lossy_file(&path)?;
        let out = crate::run_search::search(&id, &text, &matcher, q.skip)?;
        log_lean_retrieve(&id, out["content"].as_str().map_or(0, str::len));
        return Ok(out);
    }

    let line_range = q.lines.as_deref().map(parse_line_range).transpose()?;
    if q.head.is_none()
        && q.tail.is_none()
        && line_range.is_none()
        && q.grep.is_none()
        && fs::metadata(&path).is_ok_and(|m| m.len() > MAX_STORE_BYTES as u64)
    {
        bail!(
            "output handle `{id}` is over the 8 MiB store cap; use --grep with --tail, --head, or --lines"
        );
    }

    let grep_re = q.grep.as_deref().and_then(|pat| Regex::new(pat).ok());
    let grep_needle = q
        .grep
        .as_deref()
        .filter(|_| grep_re.is_none())
        .map(str::to_ascii_lowercase);

    let file = fs::File::open(&path).with_context(|| format!("open {}", path.display()))?;
    let mut reader = BufReader::new(file);
    let mut raw_buf: Vec<u8> = Vec::new();
    let mut total_lines = 0usize;
    let mut selected_vec: Vec<(usize, String)> = Vec::new();
    let mut selected_wire = 0usize;
    let mut selected_tail: VecDeque<(usize, String, usize)> = VecDeque::new();
    let mut tail_wire = 0usize;
    let mut truncated = false;
    let mut stopped_early = false;
    let mut next_start: Option<usize> = None;

    loop {
        raw_buf.clear();
        let n = reader
            .read_until(b'\n', &mut raw_buf)
            .with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        total_lines += 1;
        if stopped_early {
            continue;
        }
        if let Some((a, b)) = line_range
            && (total_lines < a || total_lines > b)
        {
            continue;
        }
        let lossy = String::from_utf8_lossy(&raw_buf);
        let line = lossy.trim_end_matches('\n').trim_end_matches('\r');
        if let Some(re) = &grep_re {
            if !re.is_match(line) {
                continue;
            }
        } else if let Some(needle) = &grep_needle
            && !line.to_ascii_lowercase().contains(needle)
        {
            continue;
        }

        if let Some(h) = q.head {
            if selected_vec.len() >= h {
                continue;
            }
            let prefix_len = format!("{total_lines}: ").len();
            let sep = if selected_vec.is_empty() { 0 } else { 2 };
            let entry_wire = sep + prefix_len + json_wire_len(line);
            if selected_wire.saturating_add(entry_wire) > MAX_OUTPUT_CONTENT_WIRE_BYTES {
                truncated = true;
                stopped_early = true;
                if selected_vec.is_empty() {
                    let suffix = " ... [line truncated]";
                    let budget = MAX_OUTPUT_CONTENT_WIRE_BYTES
                        .saturating_sub(prefix_len + json_wire_len(suffix));
                    let cut = truncate_to_wire_budget(line, budget);
                    selected_vec.push((total_lines, format!("{cut}{suffix}")));
                    next_start = Some(total_lines + 1);
                } else {
                    next_start = Some(total_lines);
                }
            } else {
                selected_vec.push((total_lines, line.to_string()));
                selected_wire = selected_wire.saturating_add(entry_wire);
            }
        } else if let Some(t) = q.tail {
            if t > 0 {
                if selected_tail.len() == t
                    && let Some((_, _, dropped_wire)) = selected_tail.pop_front()
                {
                    tail_wire = tail_wire.saturating_sub(dropped_wire);
                }
                let prefix_len = format!("{total_lines}: ").len();
                let mut stored_line = line.to_string();
                let mut entry_wire = prefix_len + json_wire_len(&stored_line);
                if entry_wire > MAX_OUTPUT_CONTENT_WIRE_BYTES {
                    let suffix = " ... [line truncated]";
                    let budget = MAX_OUTPUT_CONTENT_WIRE_BYTES
                        .saturating_sub(prefix_len + json_wire_len(suffix));
                    let cut = truncate_to_wire_budget(line, budget);
                    stored_line = format!("{cut}{suffix}");
                    entry_wire = prefix_len + json_wire_len(&stored_line);
                    truncated = true;
                }
                selected_tail.push_back((total_lines, stored_line, entry_wire));
                tail_wire = tail_wire.saturating_add(entry_wire);
                while selected_tail.len() > 1
                    && tail_wire.saturating_add((selected_tail.len() - 1) * 2)
                        > MAX_OUTPUT_CONTENT_WIRE_BYTES
                {
                    if let Some((_, _, dropped_wire)) = selected_tail.pop_front() {
                        tail_wire = tail_wire.saturating_sub(dropped_wire);
                        truncated = true;
                    }
                }
            }
        } else {
            let prefix_len = format!("{total_lines}: ").len();
            let sep = if selected_vec.is_empty() { 0 } else { 2 };
            let entry_wire = sep + prefix_len + json_wire_len(line);
            if selected_wire.saturating_add(entry_wire) > MAX_OUTPUT_CONTENT_WIRE_BYTES {
                truncated = true;
                stopped_early = true;
                if selected_vec.is_empty() {
                    let suffix = " ... [line truncated]";
                    let budget = MAX_OUTPUT_CONTENT_WIRE_BYTES
                        .saturating_sub(prefix_len + json_wire_len(suffix));
                    let cut = truncate_to_wire_budget(line, budget);
                    selected_vec.push((total_lines, format!("{cut}{suffix}")));
                    next_start = Some(total_lines + 1);
                } else {
                    next_start = Some(total_lines);
                }
            } else {
                selected_vec.push((total_lines, line.to_string()));
                selected_wire = selected_wire.saturating_add(entry_wire);
            }
        }
    }

    let selected: Vec<(usize, String)> = if q.head.is_none() && q.tail.is_some() {
        selected_tail
            .into_iter()
            .map(|(ln, l, _)| (ln, l))
            .collect()
    } else {
        selected_vec
    };

    let rendered = selected
        .iter()
        .map(|(ln, l)| format!("{ln}: {l}"))
        .collect::<Vec<_>>()
        .join("\n");

    log_lean_retrieve(&id, rendered.len());

    let mut out = json!({
        "id": id,
        "total_lines": total_lines,
        "returned_lines": selected.len(),
        "content": rendered,
    });
    if truncated {
        out["truncated"] = json!(true);
        if let Some(start) = next_start {
            let end = line_range.map_or(total_lines, |(_, b)| b.min(total_lines));
            if start <= end {
                out["next_lines"] = json!(format!("{start}:{end}"));
            }
        }
    }
    Ok(out)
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

#[cfg(test)]
mod w4a_store_tests {
    use super::*;

    #[test]
    fn prune_handles_removes_orphaned_tmp_files() {
        let dir = tempfile::tempdir().unwrap();
        let stale_tmp = dir.path().join(".spool-99999-1.tmp");
        let f = fs::File::create(&stale_tmp).unwrap();
        f.set_modified(UNIX_EPOCH + Duration::from_secs(1000))
            .unwrap();
        drop(f);

        let fresh_tmp = dir.path().join(".spool-99999-2.tmp");
        fs::write(&fresh_tmp, b"active").unwrap();

        prune_handles(dir.path());
        assert!(
            !stale_tmp.exists(),
            "stale orphaned .tmp spool file should be pruned"
        );
        assert!(
            fresh_tmp.exists(),
            "fresh active .tmp spool file should be kept"
        );
    }

    #[test]
    fn output_cli_streams_over_cap_handle_with_grep_and_tail_and_bounds_diff() {
        let dir = tempfile::tempdir().unwrap();
        let big = dir.path().join("h-big000000001.txt");
        {
            use std::io::Write;
            let mut f = std::io::BufWriter::new(fs::File::create(&big).unwrap());
            let pad = "x".repeat(200);
            for i in 1..=45_000 {
                if i == 44_998 || i == 44_999 {
                    writeln!(f, "needle line {i}: {pad}").unwrap();
                } else {
                    writeln!(f, "noise line {i}: {pad}").unwrap();
                }
            }
            f.flush().unwrap();
        }
        assert!(fs::metadata(&big).unwrap().len() > MAX_STORE_BYTES as u64);

        let streamed = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some("h-big000000001".to_string()),
                grep: Some("needle".to_string()),
                head: None,
                tail: Some(1),
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert_eq!(streamed["total_lines"], 45_000);
        assert_eq!(streamed["returned_lines"], 1);
        assert!(
            streamed["content"]
                .as_str()
                .unwrap()
                .contains("44999: needle line 44999")
        );

        let diff_err = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: None,
                grep: None,
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: Some(("h-big000000001".to_string(), "h-big000000001".to_string())),
            },
        );
        assert!(
            diff_err.is_err(),
            "--diff on >8 MiB handle must be rejected"
        );
    }

    #[test]
    fn spool_file_caps_size_and_appends_truncation_marker() {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = SpoolFile::create_with_cap(dir.path().to_path_buf(), 16).unwrap();
        spool.write_all(b"0123456789").unwrap();
        spool.write_all(b"abcdefghij").unwrap(); // straddles 16-byte cap
        spool.write_all(b"ignored trailing bytes").unwrap(); // after truncation
        assert_eq!(spool.total_bytes, 42);
        let id = spool.finish().unwrap();
        let content = fs::read(dir.path().join(format!("{id}.txt"))).unwrap();
        let expected_marker = SPOOL_TRUNCATION_MARKER;
        assert_eq!(
            content,
            [b"0123456789abcdef".as_slice(), expected_marker].concat()
        );
        assert_eq!(
            content.len(),
            16 + expected_marker.len(),
            "marker must be written once"
        );
    }

    #[test]
    fn prune_dir_total_bytes_evicts_oldest_until_under_cap() {
        let dir = tempfile::tempdir().unwrap();
        let write_aged = |name: &str, bytes: &[u8], secs: u64| {
            let p = dir.path().join(name);
            let mut f = fs::File::create(&p).unwrap();
            f.write_all(bytes).unwrap();
            f.set_modified(UNIX_EPOCH + Duration::from_secs(secs))
                .unwrap();
        };
        write_aged("h-old.txt", &[b'a'; 100], 100);
        write_aged("h-mid.txt", &[b'b'; 100], 200);
        write_aged("h-new.txt", &[b'c'; 100], 300);
        write_aged("keep.log", &[b'x'; 500], 50);

        prune_dir_total_bytes(dir.path(), "txt", 150);
        assert!(!dir.path().join("h-old.txt").exists());
        assert!(!dir.path().join("h-mid.txt").exists());
        assert!(dir.path().join("h-new.txt").exists());
        assert!(dir.path().join("keep.log").exists());
    }

    #[test]
    fn output_cli_reads_non_utf8_bytes_lossily_across_all_modes() {
        let dir = tempfile::tempdir().unwrap();
        let id = "h-latin1000001";
        let id2 = "h-latin1000002";
        fs::write(
            dir.path().join(format!("{id}.txt")),
            b"caf\xe9 line one\nsecond needle line\n",
        )
        .unwrap();
        fs::write(
            dir.path().join(format!("{id2}.txt")),
            b"caf\xe9 line one\nsecond changed line\n",
        )
        .unwrap();

        let base = |id: &str| OutputQuery {
            id: Some(id.to_string()),
            grep: None,
            head: None,
            tail: None,
            lines: None,
            search: None,
            regex: false,
            skip: 0,
            diff: None,
        };

        let full = output_cli_in(dir.path(), &base(id)).unwrap();
        assert!(full["content"].as_str().unwrap().contains("caf\u{FFFD}"));
        assert!(full.get("truncated").is_none());

        let mut q = base(id);
        q.lines = Some("1:1".to_string());
        let lines = output_cli_in(dir.path(), &q).unwrap();
        assert!(lines["content"].as_str().unwrap().contains("caf\u{FFFD}"));

        let mut q = base(id);
        q.grep = Some("caf".to_string());
        let grep = output_cli_in(dir.path(), &q).unwrap();
        assert_eq!(grep["returned_lines"], 1);
        assert!(grep["content"].as_str().unwrap().contains("caf\u{FFFD}"));

        let mut q = base(id);
        q.head = Some(1);
        let head = output_cli_in(dir.path(), &q).unwrap();
        assert!(head["content"].as_str().unwrap().contains("caf\u{FFFD}"));

        let mut q = base(id);
        q.tail = Some(2);
        let tail = output_cli_in(dir.path(), &q).unwrap();
        assert!(tail["content"].as_str().unwrap().contains("caf\u{FFFD}"));

        let mut q = base(id);
        q.search = Some("caf".to_string());
        let search = output_cli_in(dir.path(), &q).unwrap();
        assert!(search["content"].as_str().unwrap().contains("caf\u{FFFD}"));

        let diff = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: None,
                grep: None,
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: Some((id.to_string(), id2.to_string())),
            },
        )
        .unwrap();
        assert!(diff["diff"].as_str().unwrap().contains("caf\u{FFFD}"));
    }

    #[test]
    fn output_cli_bounds_1mib_handle_under_256k_and_pages_with_next_lines() {
        let dir = tempfile::tempdir().unwrap();
        let id = "h-1mib00000001";
        {
            use std::io::Write;
            let mut f = std::io::BufWriter::new(
                fs::File::create(dir.path().join(format!("{id}.txt"))).unwrap(),
            );
            let pad = "a\"b\\c".repeat(40); // includes JSON-escaped quotes and backslashes
            for i in 1..=5_000 {
                writeln!(f, "row {i}: {pad}").unwrap();
            }
            f.flush().unwrap();
        }
        assert!(
            fs::metadata(dir.path().join(format!("{id}.txt")))
                .unwrap()
                .len()
                >= 1_000_000
        );

        let full = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(id.to_string()),
                grep: None,
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert!(full.to_string().len() <= 256_000);
        assert_eq!(full["truncated"], true);
        assert_eq!(full["total_lines"], 5_000);
        let next_lines = full["next_lines"].as_str().unwrap().to_string();
        assert!(next_lines.ends_with(":5000"));

        // Follow-up page using `next_lines` must also stay under 256k and advance.
        let page2 = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(id.to_string()),
                grep: None,
                head: None,
                tail: None,
                lines: Some(next_lines.clone()),
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert!(page2.to_string().len() <= 256_000);
        assert_eq!(page2["truncated"], true);
        assert_ne!(page2["next_lines"].as_str().unwrap(), next_lines);

        // --grep on 1 MiB handle stays under 256k and sets next_lines.
        let grep = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(id.to_string()),
                grep: Some("row".to_string()),
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert!(grep.to_string().len() <= 256_000);
        assert_eq!(grep["truncated"], true);
        assert!(grep["next_lines"].as_str().is_some());

        // --tail on 1 MiB handle stays under 256k and keeps the final line.
        let tail = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(id.to_string()),
                grep: None,
                head: None,
                tail: Some(5_000),
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert!(tail.to_string().len() <= 256_000);
        assert_eq!(tail["truncated"], true);
        assert!(
            tail["content"]
                .as_str()
                .unwrap()
                .contains("5000: row 5000:")
        );
    }

    #[test]
    fn output_cli_handles_empty_and_single_huge_line() {
        let dir = tempfile::tempdir().unwrap();
        let empty_id = "h-empty0000001";
        fs::write(dir.path().join(format!("{empty_id}.txt")), b"").unwrap();
        let empty = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(empty_id.to_string()),
                grep: None,
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert_eq!(empty["total_lines"], 0);
        assert_eq!(empty["returned_lines"], 0);
        assert!(empty.get("truncated").is_none());

        let huge_id = "h-hugeline0001";
        let huge = format!("{}\nsecond\n", "x".repeat(300_000));
        fs::write(dir.path().join(format!("{huge_id}.txt")), huge.as_bytes()).unwrap();
        let out = output_cli_in(
            dir.path(),
            &OutputQuery {
                id: Some(huge_id.to_string()),
                grep: None,
                head: None,
                tail: None,
                lines: None,
                search: None,
                regex: false,
                skip: 0,
                diff: None,
            },
        )
        .unwrap();
        assert!(out.to_string().len() <= 256_000);
        assert_eq!(out["truncated"], true);
        assert_eq!(out["returned_lines"], 1);
        assert_eq!(out["next_lines"], "2:2");
    }
}
