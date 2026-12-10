use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RepeatEntry {
    sig: String,
    handle: String,
    exit_code: i32,
    raw_bytes: usize,
    count: u32,
    updated_at_secs: u64,
}

pub(super) fn repeat_state_path() -> Result<PathBuf> {
    let dir = crate::state::state_dir()?.join("usage");
    crate::state::ensure_private_dir(&dir)?;
    Ok(dir.join("repeat-runs.json"))
}

pub(super) fn repeat_key(cwd: &Path, cmd: &[String]) -> String {
    let joined = format!("{}|{}", cwd.to_string_lossy(), cmd.join("\0"));
    footnote_core::hash(joined.as_bytes())[..16].to_string()
}

/// Normalize timing/address jitter out of failing diagnostics while keeping every error, path, line number,
/// and assertion value intact (#381).
pub(super) fn failure_signature(filtered: &str) -> String {
    static TIME_RE: OnceLock<Option<Regex>> = OnceLock::new();
    static HEX_RE: OnceLock<Option<Regex>> = OnceLock::new();
    let time_re = TIME_RE
        .get_or_init(|| Regex::new(r"\b\d+(?:\.\d+)?\s*(?:ms|s)\b").ok())
        .as_ref();
    let hex_re = HEX_RE
        .get_or_init(|| Regex::new(r"\b0x[0-9a-fA-F]{6,}\b").ok())
        .as_ref();

    let clean = strip_ansi(filtered);
    let mut norm = String::new();
    for line in clean.lines() {
        let t = line.trim();
        if t.is_empty() {
            continue;
        }
        let s = match time_re {
            Some(re) => re.replace_all(t, "<T>").into_owned(),
            None => t.to_string(),
        };
        let s = match hex_re {
            Some(re) => re.replace_all(&s, "<HEX>").into_owned(),
            None => s,
        };
        norm.push_str(&s);
        norm.push('\n');
    }
    footnote_core::hash(norm.as_bytes())[..24].to_string()
}

pub(super) fn load_repeat_state(path: &Path) -> BTreeMap<String, RepeatEntry> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub(super) fn save_repeat_state(path: &Path, mut map: BTreeMap<String, RepeatEntry>) {
    let now = footnote_core::now_secs();
    map.retain(|_, v| now.saturating_sub(v.updated_at_secs) <= REPEAT_WINDOW_SECS);
    if map.len() > MAX_REPEAT_ENTRIES {
        let mut by_age: Vec<(u64, String)> = map
            .iter()
            .map(|(k, v)| (v.updated_at_secs, k.clone()))
            .collect();
        by_age.sort_by_key(|(t, _)| *t);
        for (_, old_k) in by_age.into_iter().take(map.len() - MAX_REPEAT_ENTRIES) {
            map.remove(&old_k);
        }
    }
    let tmp = path.with_extension("json.tmp");
    if let Ok(bytes) = serde_json::to_vec(&map)
        && fs::write(&tmp, bytes).is_ok()
    {
        let _ = fs::rename(&tmp, path);
    }
}

pub(super) fn clear_repeat_entry(cwd: &Path, cmd: &[String]) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    if !path.is_file() {
        return;
    }
    let mut map = load_repeat_state(&path);
    if map.remove(&repeat_key(cwd, cmd)).is_some() {
        save_repeat_state(&path, map);
    }
}

pub(super) fn check_and_bump_repeat(
    cwd: &Path,
    cmd: &[String],
    sig: &str,
    exit_code: i32,
) -> Option<(String, u32)> {
    let path = repeat_state_path().ok()?;
    let mut map = load_repeat_state(&path);
    let key = repeat_key(cwd, cmd);
    let now = footnote_core::now_secs();
    let entry = map.get_mut(&key)?;
    if now.saturating_sub(entry.updated_at_secs) > REPEAT_WINDOW_SECS
        || entry.sig != sig
        || entry.exit_code != exit_code
    {
        return None;
    }
    let handle_file = outputs_dir().ok()?.join(format!("{}.txt", entry.handle));
    if !handle_file.is_file() {
        return None;
    }
    entry.count = entry.count.saturating_add(1);
    entry.updated_at_secs = now;
    let res = (entry.handle.clone(), entry.count);
    save_repeat_state(&path, map);
    Some(res)
}

pub(super) fn record_repeat_entry(
    cwd: &Path,
    cmd: &[String],
    sig: String,
    handle: String,
    exit_code: i32,
    raw_bytes: usize,
) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    let mut map = load_repeat_state(&path);
    map.insert(
        repeat_key(cwd, cmd),
        RepeatEntry {
            sig,
            handle,
            exit_code,
            raw_bytes,
            count: 1,
            updated_at_secs: footnote_core::now_secs(),
        },
    );
    save_repeat_state(&path, map);
}

pub(super) fn format_repeat_delta(
    family: CommandFamily,
    cmd: &[String],
    exit_code: i32,
    count: u32,
    filtered: &str,
    raw_bytes: usize,
    prior_handle: &str,
) -> Option<String> {
    let cmd_preview: String = cmd.join(" ").chars().take(72).collect();
    let diag_lines = filtered.lines().filter(|l| !l.trim().is_empty()).count();
    let first_marker = filtered
        .lines()
        .find(|l| is_important_line(l))
        .or_else(|| filtered.lines().find(|l| !l.trim().is_empty()))
        .unwrap_or("identical failure")
        .trim();
    let first_marker: String = first_marker.chars().take(100).collect();
    let line1 =
        format!("repeat failure (#{count} identical in session, exit {exit_code}): {cmd_preview}");
    let line2 = format!("same diagnostic ({diag_lines} lines) — {first_marker}");
    let body_len = line1.len() + 1 + line2.len();
    let pct = 100usize.saturating_sub(
        (body_len.saturating_mul(100))
            .checked_div(raw_bytes)
            .unwrap_or(100),
    );
    let line3 = format!(
        "[footnote: {} repeat-delta {}B -> {}B (-{}%) | prior full: footnote output {} [--grep|--search pat]]",
        family.as_str(),
        raw_bytes,
        body_len,
        pct,
        prior_handle
    );
    Some(format!("{line1}\n{line2}\n{line3}\n"))
}
