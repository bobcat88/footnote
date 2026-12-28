use super::*;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) struct RepeatEntry {
    sig: String,
    handle: String,
    exit_code: i32,
    raw_bytes: usize,
    count: u32,
    updated_at_secs: u64,
    #[serde(default)]
    failed_tests: Vec<String>,
}

pub(super) struct PartialFailureDelta {
    pub(super) prior_handle: String,
    pub(super) fixed: Vec<String>,
    pub(super) unchanged: Vec<String>,
    pub(super) new: Vec<String>,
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
    if let Ok(bytes) = serde_json::to_vec(&map)
        && let Err(err) = crate::atomic::write_bytes_atomic(path, &bytes)
    {
        eprintln!("footnote run: failed to persist repeat state: {err}");
    }
}

pub(super) fn clear_repeat_entry(cwd: &Path, cmd: &[String]) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    let Some(_lock) = super::hook::lock_run_state_file(&path) else {
        return;
    };
    if !path.is_file() {
        return;
    }
    let mut map: BTreeMap<String, RepeatEntry> = load_json_or_default(&path);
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
    let _lock = super::hook::lock_run_state_file(&path)?;
    let mut map: BTreeMap<String, RepeatEntry> = load_json_or_default(&path);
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
    failed_tests: Vec<String>,
) {
    let Ok(path) = repeat_state_path() else {
        return;
    };
    let Some(_lock) = super::hook::lock_run_state_file(&path) else {
        return;
    };
    let mut map: BTreeMap<String, RepeatEntry> = load_json_or_default(&path);
    map.insert(
        repeat_key(cwd, cmd),
        RepeatEntry {
            sig,
            handle,
            exit_code,
            raw_bytes,
            count: 1,
            updated_at_secs: footnote_core::now_secs(),
            failed_tests,
        },
    );
    save_repeat_state(&path, map);
}

/// Extract failing test names from cargo test, nextest, pytest, go test, or ctest output.
pub(super) fn extract_failed_tests(text: &str) -> Vec<String> {
    let clean = strip_ansi(text);
    let mut names: Vec<String> = Vec::new();
    let mut push = |name: &str| {
        let trimmed = name.trim();
        if !trimmed.is_empty() && !names.iter().any(|n| n == trimmed) {
            names.push(trimmed.to_string());
        }
    };
    for line in clean.lines() {
        let t = line.trim();
        if let Some(rest) = t.strip_prefix("test ")
            && let Some(name) = rest.strip_suffix(" ... FAILED")
        {
            push(name);
        } else if let Some(rest) = t.strip_prefix("---- ")
            && let Some(name) = rest.strip_suffix(" stdout ----")
        {
            push(name);
        } else if let Some(rest) = t.strip_prefix("FAILED ") {
            let name = rest.split(" - ").next().unwrap_or(rest);
            push(name);
        } else if let Some(rest) = t.strip_prefix("--- FAIL: ") {
            let name = rest.split_whitespace().next().unwrap_or(rest);
            push(name);
        } else if t.contains(" Test #")
            && t.contains("***Failed")
            && let Some((_, after_hash)) = t.split_once(" Test #")
            && let Some((_, after_colon)) = after_hash.split_once(':')
        {
            let name = after_colon.split('.').next().unwrap_or(after_colon).trim();
            push(name);
        }
    }
    names
}

pub(super) fn check_partial_delta(
    cwd: &Path,
    cmd: &[String],
    sig: &str,
    curr_failed: &[String],
) -> Option<PartialFailureDelta> {
    let path = repeat_state_path().ok()?;
    let handles_dir = outputs_dir().ok()?;
    check_partial_delta_in(&path, &handles_dir, cwd, cmd, sig, curr_failed)
}

pub(super) fn check_partial_delta_in(
    state_path: &Path,
    handles_dir: &Path,
    cwd: &Path,
    cmd: &[String],
    sig: &str,
    curr_failed: &[String],
) -> Option<PartialFailureDelta> {
    if curr_failed.is_empty() {
        return None;
    }
    let map: BTreeMap<String, RepeatEntry> = load_json_or_default(state_path);
    let entry = map.get(&repeat_key(cwd, cmd))?;
    let now = footnote_core::now_secs();
    if now.saturating_sub(entry.updated_at_secs) > REPEAT_WINDOW_SECS
        || entry.sig == sig
        || entry.failed_tests.is_empty()
    {
        return None;
    }
    let handle_file = handles_dir.join(format!("{}.txt", entry.handle));
    if !handle_file.is_file() {
        return None;
    }
    let fixed: Vec<String> = entry
        .failed_tests
        .iter()
        .filter(|t| !curr_failed.contains(t))
        .cloned()
        .collect();
    let unchanged: Vec<String> = curr_failed
        .iter()
        .filter(|t| entry.failed_tests.contains(t))
        .cloned()
        .collect();
    let new: Vec<String> = curr_failed
        .iter()
        .filter(|t| !entry.failed_tests.contains(t))
        .cloned()
        .collect();
    if fixed.is_empty() && new.is_empty() {
        return None;
    }
    Some(PartialFailureDelta {
        prior_handle: entry.handle.clone(),
        fixed,
        unchanged,
        new,
    })
}

/// Format a partial-failure semantic delta with `fixed`, `unchanged`, `new` + diagnostics for `new` failures.
pub(super) fn format_partial_delta(
    delta: &PartialFailureDelta,
    raw_output: &str,
    filtered_body: &str,
) -> String {
    let mut out = vec![
        format!("partial-failure delta (prior: {}):", delta.prior_handle),
        format!("fixed: [{}]", delta.fixed.join(", ")),
        format!("unchanged: [{}]", delta.unchanged.join(", ")),
        format!("new: [{}]", delta.new.join(", ")),
    ];

    if !delta.new.is_empty() {
        let clean = strip_ansi(raw_output);
        let mut in_section_for_new = false;
        let mut in_section_for_unchanged = false;
        let mut diag_lines: Vec<String> = Vec::new();

        for line in clean.lines() {
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("---- ")
                && let Some(name) = rest.strip_suffix(" stdout ----")
            {
                let name = name.trim();
                in_section_for_new = delta.new.iter().any(|n| n == name);
                in_section_for_unchanged = delta.unchanged.iter().any(|n| n == name);
                if in_section_for_new {
                    diag_lines.push(line.to_string());
                }
                continue;
            }
            if t == "failures:" || t.starts_with("test result:") {
                in_section_for_new = false;
                in_section_for_unchanged = false;
                diag_lines.push(line.to_string());
                continue;
            }
            if in_section_for_new {
                diag_lines.push(line.to_string());
                continue;
            }
            if in_section_for_unchanged {
                continue;
            }
            if delta.new.iter().any(|n| t.contains(n.as_str()))
                && (t.contains("FAILED") || t.contains("***Failed") || t.contains("FAIL:"))
            {
                diag_lines.push(line.to_string());
            }
        }

        if diag_lines.is_empty() {
            // Fallback to filtered_body lines that don't mention unchanged tests
            for line in filtered_body.lines() {
                if !delta.unchanged.iter().any(|u| line.contains(u.as_str())) {
                    diag_lines.push(line.to_string());
                }
            }
        }
        if !diag_lines.is_empty() {
            out.push(String::new());
            out.extend(diag_lines);
        }
    }

    out.join("\n")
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

#[cfg(test)]
mod w4a_repeat_tests {
    use super::*;

    #[test]
    fn save_repeat_state_uses_unique_atomic_temp_under_lock() {
        let t = tempfile::tempdir().unwrap();
        let path = t.path().join("repeat.json");
        std::thread::scope(|s| {
            for idx in 0..8 {
                let path = &path;
                s.spawn(move || {
                    let _lock = super::hook::lock_run_state_file(path).unwrap();
                    let mut map: BTreeMap<String, RepeatEntry> = load_json_or_default(path);
                    map.insert(
                        format!("k-{idx}"),
                        RepeatEntry {
                            sig: "sig".to_string(),
                            handle: format!("h-{idx}"),
                            exit_code: 1,
                            raw_bytes: 100,
                            count: 1,
                            updated_at_secs: footnote_core::now_secs(),
                            failed_tests: Vec::new(),
                        },
                    );
                    save_repeat_state(path, map);
                });
            }
        });
        let final_map: BTreeMap<String, RepeatEntry> = load_json_or_default(&path);
        assert_eq!(final_map.len(), 8);
    }

    #[test]
    fn check_partial_delta_requires_prior_handle_on_disk() {
        let t = tempfile::tempdir().unwrap();
        let state_path = t.path().join("repeat.json");
        let handles_dir = t.path().join("outputs");
        fs::create_dir_all(&handles_dir).unwrap();
        let cwd = Path::new("/repo");
        let cmd = vec!["cargo".to_string(), "test".to_string()];

        let mut map = BTreeMap::new();
        map.insert(
            repeat_key(cwd, &cmd),
            RepeatEntry {
                sig: "old-sig".to_string(),
                handle: "h-prior0000001".to_string(),
                exit_code: 101,
                raw_bytes: 500,
                count: 1,
                updated_at_secs: footnote_core::now_secs(),
                failed_tests: vec!["t_a".to_string(), "t_b".to_string()],
            },
        );
        save_repeat_state(&state_path, map);

        let curr_failed = vec!["t_b".to_string(), "t_c".to_string()];
        // Pruned/missing handle must not produce a delta referencing it.
        assert!(
            check_partial_delta_in(
                &state_path,
                &handles_dir,
                cwd,
                &cmd,
                "new-sig",
                &curr_failed
            )
            .is_none()
        );

        // Once the prior handle exists on disk, the delta is emitted normally.
        fs::write(handles_dir.join("h-prior0000001.txt"), b"prior output").unwrap();
        let delta = check_partial_delta_in(
            &state_path,
            &handles_dir,
            cwd,
            &cmd,
            "new-sig",
            &curr_failed,
        )
        .expect("expected partial delta when prior handle exists");
        assert_eq!(delta.prior_handle, "h-prior0000001");
        assert_eq!(delta.fixed, vec!["t_a"]);
        assert_eq!(delta.unchanged, vec!["t_b"]);
        assert_eq!(delta.new, vec!["t_c"]);
    }
}
