//! Skill suggestions (#280): one small keyword index per theme of skill names and descriptions, searched on each prompt when
//! `memory.skills` is on. Layout: `<state>/skills/<theme>.db`, its documents in `<state>/skills/<theme>/<name>.md` and the
//! SKILL.md each came from in `<state>/skills/<theme>.json`. Indexing a theme switches it on; removing it switches it off.
//!
//! Topic-word rule: the top hit is suggested only when it holds at least 40% of the
//! prompt's topic words. Keyword ranking with that rule matched ranking by meaning on theme-sized sets, so no model is loaded.
//!
//! The theme `agent` is reserved for the agent skill layer (#444, `crate::agent_skills`): an agent version of a skill is
//! suggested in place of the curated skill of the same name, its project's version first.
use anyhow::{Context, Result, ensure};
use serde_json::{Map, Value, json};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

/// Share of the query's topic words the top hit must hold (lexical fallback gate).
const COVERAGE: f64 = 0.4;
/// Minimum `dense_cosine` on hybrid search when resident embedding models are loaded (#469, LEAN-18).
pub(crate) const MEANING_COSINE_GATE: f64 = 0.65;
/// Past this size plain coding prompts start getting skills they do not need (the eval's 238-skill row).
pub(crate) const MAX_SKILLS: usize = 100;
/// Skills suggested per prompt, across all themes.
pub const MAX_SUGGESTED: usize = 2;

pub(crate) fn dir(state: &Path) -> PathBuf {
    state.join("skills")
}

fn check_theme(theme: &str) -> Result<()> {
    ensure!(
        theme != crate::agent_skills::THEME,
        "the theme `{theme}` holds the agent's own skills: `footnote skills revisions`, `restore` and `drop` manage it"
    );
    ensure!(
        !theme.is_empty()
            && theme.len() <= 40
            && theme
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-'),
        "theme names use a-z, 0-9 and '-' (at most 40 characters)"
    );
    Ok(())
}

/// `name` and `description` of a SKILL.md front matter. A description may continue on indented lines or be a YAML block
/// (`>-`, `|`).
pub(crate) fn front_matter(text: &str) -> Option<(String, String)> {
    let body = text.strip_prefix("---")?.trim_start_matches(['\r', '\n']);
    let front = &body[..body.find("\n---")?];
    let (mut name, mut desc, mut in_desc) = (None, String::new(), false);
    for line in front.lines() {
        let key = !line.starts_with([' ', '\t']) && line.contains(':');
        if key {
            in_desc = false;
            let (k, v) = line.split_once(':')?;
            match k.trim() {
                "name" => name = Some(unquote(v)),
                "description" => {
                    in_desc = true;
                    desc = v.trim().trim_start_matches(['>', '|', '-']).to_string();
                }
                _ => {}
            }
        } else if in_desc {
            desc.push(' ');
            desc.push_str(line.trim());
        }
    }
    let desc = unquote(&desc.split_whitespace().collect::<Vec<_>>().join(" "));
    let name = name.filter(|n| !n.is_empty())?;
    (!desc.is_empty()).then_some((name, desc))
}

fn unquote(s: &str) -> String {
    s.trim().trim_matches(['"', '\'']).to_string()
}

fn clean_stem(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect()
}

/// The pre-hash file stem used before uppercase names and scopes were suffixed with a digest.
/// Differs from [`file_stem`] only when `name` contains ASCII uppercase bytes.
pub(crate) fn legacy_file_stem(name: &str) -> String {
    let clean = clean_stem(name);
    if clean == name {
        clean
    } else {
        let digest = footnote_core::hash(name.as_bytes());
        format!("{clean}-{}", &digest[..8])
    }
}

/// A file name for a skill name (plugin names carry ':').
pub(crate) fn file_stem(name: &str) -> String {
    let clean = clean_stem(name);
    if clean == name && !name.bytes().any(|b| b.is_ascii_uppercase()) {
        clean
    } else {
        let digest = footnote_core::hash(name.as_bytes());
        format!("{clean}-{}", &digest[..8])
    }
}

/// Resolves an existing directory under `parent` for `name`, preferring the hashed [`file_stem`]
/// and falling back to [`legacy_file_stem`] only when it exists and `matches` confirms identity.
pub(crate) fn resolve_existing_dir(
    parent: &Path,
    name: &str,
    matches: impl Fn(&Path) -> bool,
) -> PathBuf {
    let stem = file_stem(name);
    let current = parent.join(&stem);
    if current.exists() && matches(&current) {
        return current;
    }
    let legacy = legacy_file_stem(name);
    if legacy != stem {
        let fallback = parent.join(&legacy);
        if fallback.exists() && matches(&fallback) {
            return fallback;
        }
    }
    current
}

fn collect_skill_entries(folders: &[PathBuf]) -> Result<(Map<String, Value>, usize)> {
    let mut found: Map<String, Value> = Map::new();
    let mut skipped = 0;
    for folder in folders {
        ensure!(folder.is_dir(), "{} is not a folder", folder.display());
        // The folder the user names may be a link (a dotfiles setup); nothing under it may be.
        let real =
            fs::canonicalize(folder).with_context(|| format!("resolve {}", folder.display()))?;
        for e in walkdir::WalkDir::new(folder)
            .into_iter()
            .filter_entry(|e| {
                e.depth() == 0 || !e.file_name().to_str().is_some_and(|n| n.starts_with('.'))
            })
            .filter_map(Result::ok)
        {
            if e.file_name() != "SKILL.md" {
                continue;
            }
            let Some((name, desc)) = e
                .path()
                .strip_prefix(folder)
                .ok()
                .filter(|_| !e.path_is_symlink())
                .and_then(|rel| footnote_core::bounded_read(&real.join(rel)).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .as_deref()
                .and_then(front_matter)
            else {
                skipped += 1;
                continue;
            };
            let stem = file_stem(&name);
            if !found.contains_key(&stem) {
                found.insert(
                    stem,
                    json!({"name": name, "path": e.path(), "description": desc}),
                );
            }
        }
    }
    Ok((found, skipped))
}

/// The distinct skill file stems under `folders` (folders that are not there hold none).
fn skill_stems(folders: &[PathBuf]) -> HashSet<String> {
    let existing: Vec<PathBuf> = folders.iter().filter(|p| p.is_dir()).cloned().collect();
    collect_skill_entries(&existing)
        .map(|(found, _)| found.into_iter().map(|(stem, _)| stem).collect())
        .unwrap_or_default()
}

/// `footnote skills index <theme> <folders>`: every SKILL.md under the folders, the first of each name kept.
pub fn index(state: &Path, theme: &str, folders: &[PathBuf]) -> Result<Value> {
    check_theme(theme)?;
    let (found, skipped) = collect_skill_entries(folders)?;
    ensure!(
        !found.is_empty(),
        "no SKILL.md with a name and a description under those folders"
    );
    ensure!(
        found.len() <= MAX_SKILLS,
        "{} skills: a theme holds at most {MAX_SKILLS}, split them into themes",
        found.len()
    );
    remove(state, theme)?;
    let db = write_theme(state, theme, &dir(state).join(theme), &found)?;
    Ok(json!({"theme": theme, "skills": found.len(), "skipped": skipped, "db": db}))
}

/// Writes a theme's documents to `docs` (one `<key>.md` per skill, holding its name and description), its keyword index
/// and its source map, which switches it on. A previous index must be cleared first.
pub(crate) fn write_theme(
    state: &Path,
    theme: &str,
    docs: &Path,
    found: &Map<String, Value>,
) -> Result<PathBuf> {
    let root = dir(state);
    footnote_core::no_links(&root)?;
    footnote_core::no_links(docs)?;
    if docs.exists() {
        fs::remove_dir_all(docs)?;
    }
    footnote_core::state::ensure_private_dir(docs)?;
    for (key, s) in found {
        let (name, desc) = (
            s["name"].as_str().unwrap_or_default(),
            s["description"].as_str().unwrap_or_default(),
        );
        crate::atomic::write_bytes_atomic(
            &docs.join(format!("{key}.md")),
            format!("# {name}\n\n{desc}\n").as_bytes(),
        )?;
    }
    let db = root.join(format!("{theme}.db"));
    footnote_core::no_links(&db)?;
    let mut c = crate::app::open(&db, true)?;
    footnote_library::index(
        &mut c,
        docs,
        &[docs.to_path_buf()],
        MAX_SKILLS,
        16,
        &mut |_, _| {},
    )?;
    crate::lexical::sync(&c)?;
    // Best-effort semantic indexing for hybrid skill ranking when resident models are on (#278, #469).
    if let Ok(models) = crate::models::in_use(state) {
        let valid: Vec<PathBuf> = models
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .collect();
        if !valid.is_empty() {
            let _ = footnote_search::semantic::rebuild(&mut c, &valid);
        }
    }
    let map = root.join(format!("{theme}.json"));
    footnote_core::no_links(&map)?;
    crate::atomic::write_bytes_atomic(&map, &serde_json::to_vec_pretty(found)?)?;
    Ok(db)
}

/// Reads and parses a theme's `<theme>.json` source map. Returns `Ok(None)` only when the file does not exist
/// (`ErrorKind::NotFound`), and propagates I/O or JSON errors so callers never overwrite or clear a live index.
fn read_theme_map(map_path: &Path) -> Result<Option<Map<String, Value>>> {
    let bytes = match footnote_core::bounded_read(map_path) {
        Ok(bytes) => bytes,
        Err(err)
            if err
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(err) => {
            return Err(err).with_context(|| format!("reading {}", map_path.display()));
        }
    };
    let found: Map<String, Value> = serde_json::from_slice(&bytes)
        .with_context(|| format!("parsing {}", map_path.display()))?;
    Ok(Some(found))
}

/// Incrementally updates a single skill entry in an existing theme index (`<theme>.db` and `<theme>.json`).
/// Returns `Ok(false)` when the theme index or source map does not exist yet so the caller can fall back to a full rebuild.
pub(crate) fn upsert_theme_doc(
    state: &Path,
    theme: &str,
    docs: &Path,
    key: &str,
    entry: &Value,
) -> Result<bool> {
    let root = dir(state);
    let db = root.join(format!("{theme}.db"));
    let map_path = root.join(format!("{theme}.json"));
    if !db.is_file() || !map_path.is_file() || !docs.is_dir() {
        return Ok(false);
    }
    footnote_core::no_links(&root)?;
    footnote_core::no_links(docs)?;
    footnote_core::no_links(&db)?;
    footnote_core::no_links(&map_path)?;
    let Some(mut found) = read_theme_map(&map_path)? else {
        return Ok(false);
    };
    if !found.contains_key(key) && found.len() >= MAX_SKILLS {
        anyhow::bail!("the agent layer holds at most {MAX_SKILLS} live skills: drop some first");
    }
    let (name, desc) = (
        entry["name"].as_str().unwrap_or_default(),
        entry["description"].as_str().unwrap_or_default(),
    );
    let doc_path = docs.join(format!("{key}.md"));
    footnote_core::no_links(&doc_path)?;
    crate::atomic::write_bytes_atomic(&doc_path, format!("# {name}\n\n{desc}\n").as_bytes())?;
    let mut c = crate::app::open(&db, true)?;
    footnote_library::index(
        &mut c,
        docs,
        &[docs.to_path_buf()],
        MAX_SKILLS,
        16,
        &mut |_, _| {},
    )?;
    crate::lexical::sync(&c)?;
    if let Ok(models) = crate::models::in_use(state) {
        let valid: Vec<PathBuf> = models
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .collect();
        if !valid.is_empty() {
            let _ = footnote_search::semantic::rebuild(&mut c, &valid);
        }
    }
    found.insert(key.to_string(), entry.clone());
    crate::atomic::write_bytes_atomic(&map_path, &serde_json::to_vec_pretty(&found)?)?;
    Ok(true)
}

/// Incrementally removes a single skill entry from an existing theme index (`<theme>.db` and `<theme>.json`).
/// Returns `Ok(false)` when the theme index or source map does not exist yet so the caller can fall back to a full rebuild.
pub(crate) fn remove_theme_doc(state: &Path, theme: &str, docs: &Path, key: &str) -> Result<bool> {
    let root = dir(state);
    let db = root.join(format!("{theme}.db"));
    let map_path = root.join(format!("{theme}.json"));
    if !db.is_file() || !map_path.is_file() || !docs.is_dir() {
        return Ok(false);
    }
    footnote_core::no_links(&root)?;
    footnote_core::no_links(docs)?;
    footnote_core::no_links(&db)?;
    footnote_core::no_links(&map_path)?;
    let Some(mut found) = read_theme_map(&map_path)? else {
        return Ok(false);
    };
    found.remove(key);
    if found.is_empty() {
        clear_index(state, theme)?;
        if docs.exists() {
            footnote_core::no_links(docs)?;
            fs::remove_dir_all(docs)?;
        }
        return Ok(true);
    }
    let doc_path = docs.join(format!("{key}.md"));
    if doc_path.exists() {
        footnote_core::no_links(&doc_path)?;
        fs::remove_file(&doc_path)?;
    }
    let mut c = crate::app::open(&db, true)?;
    footnote_library::index(
        &mut c,
        docs,
        &[docs.to_path_buf()],
        MAX_SKILLS,
        16,
        &mut |_, _| {},
    )?;
    crate::lexical::sync(&c)?;
    if let Ok(models) = crate::models::in_use(state) {
        let valid: Vec<PathBuf> = models
            .into_iter()
            .map(PathBuf::from)
            .filter(|p| p.join("manifest.json").is_file())
            .collect();
        if !valid.is_empty() {
            let _ = footnote_search::semantic::rebuild(&mut c, &valid);
        }
    }
    crate::atomic::write_bytes_atomic(&map_path, &serde_json::to_vec_pretty(&found)?)?;
    Ok(true)
}

/// Deletes a theme's index and source map, never its documents or skills: the theme is off.
pub(crate) fn clear_index(state: &Path, theme: &str) -> Result<()> {
    crate::app::reader_pool::evict(&dir(state).join(format!("{theme}.db")));
    footnote_core::no_links(&dir(state))?;
    let Ok(entries) = fs::read_dir(dir(state)) else {
        return Ok(());
    };
    for e in entries.filter_map(Result::ok) {
        let n = e.file_name().to_string_lossy().into_owned();
        if n == format!("{theme}.json") || n.starts_with(&format!("{theme}.db")) {
            let p = e.path();
            // The keyword index keeps a folder next to the database.
            if footnote_core::no_links_leaf_meta(&p)?.is_ok_and(|m| m.is_dir()) {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            }
            .with_context(|| format!("removing {}", p.display()))?;
        }
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DetectedTheme {
    pub theme: String,
    pub folders: Vec<PathBuf>,
    pub skills: usize,
}

fn user_home() -> Option<PathBuf> {
    crate::home::home_dir()
}

/// Discover standard local agent skill directories under `home`.
pub fn discover_in(home: &Path) -> Vec<DetectedTheme> {
    let mut detected = Vec::new();
    let claude = home.join(".claude").join("skills");
    let codex = home.join(".codex").join("skills");
    let cc_folders: Vec<PathBuf> = [claude.clone(), codex.clone()]
        .into_iter()
        .filter(|p| p.is_dir())
        .collect();
    if !cc_folders.is_empty() {
        // Each folder is walked once: the split below reuses what the combined count read.
        let stems: Vec<(PathBuf, HashSet<String>)> = cc_folders
            .iter()
            .map(|f| (f.clone(), skill_stems(std::slice::from_ref(f))))
            .collect();
        let combined = stems
            .iter()
            .flat_map(|(_, s)| s)
            .collect::<HashSet<_>>()
            .len();
        if combined > 0 && combined <= MAX_SKILLS {
            detected.push(DetectedTheme {
                theme: "claude-codex".into(),
                folders: cc_folders,
                skills: combined,
            });
        } else if combined > MAX_SKILLS {
            for (theme, dir_path) in [("claude", claude), ("codex", codex)] {
                let count = stems
                    .iter()
                    .find(|(f, _)| *f == dir_path)
                    .map_or(0, |(_, s)| s.len());
                if count > 0 {
                    detected.push(DetectedTheme {
                        theme: theme.into(),
                        folders: vec![dir_path],
                        skills: count,
                    });
                }
            }
        }
    }

    let agents = home.join(".agents").join("skills");
    if agents.is_dir() {
        let count = skill_stems(std::slice::from_ref(&agents)).len();
        if count > 0 {
            detected.push(DetectedTheme {
                theme: "agents".into(),
                folders: vec![agents],
                skills: count,
            });
        }
    }

    let mut agy_folders = Vec::new();
    for cand in [
        home.join(".gemini").join("config").join("skills"),
        home.join(".gemini").join("antigravity").join("skills"),
    ] {
        if cand.is_dir() {
            agy_folders.push(cand);
        }
    }
    let providers = home.join(".t3/userdata/providers/antigravity");
    if let Ok(entries) = fs::read_dir(providers) {
        let mut extra: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("config").join("skills"))
            .filter(|p| p.is_dir())
            .collect();
        extra.sort();
        agy_folders.extend(extra);
    }
    if !agy_folders.is_empty() {
        let count = skill_stems(&agy_folders).len();
        if count > 0 {
            detected.push(DetectedTheme {
                theme: "antigravity".into(),
                folders: agy_folders,
                skills: count,
            });
        }
    }
    detected
}

pub fn discover_local_folders() -> Vec<DetectedTheme> {
    user_home().map_or_else(Vec::new, |h| discover_in(&h))
}

fn list_with_detected(state: &Path, detected_list: &[DetectedTheme]) -> Value {
    let mut themes = vec![];
    let mut indexed_names = std::collections::HashSet::new();
    for (theme, map) in themes_on(state) {
        indexed_names.insert(theme.clone());
        themes.push(json!({"theme": theme, "skills": map.len()}));
    }
    let detected: Vec<Value> = detected_list
        .iter()
        .map(|d| {
            json!({
                "theme": d.theme,
                "skills": d.skills,
                "indexed": indexed_names.contains(&d.theme),
                "folders": d.folders,
            })
        })
        .collect();
    json!({"themes": themes, "agent": crate::agent_skills::list(state), "detected": detected})
}

/// `footnote skills list`: the themes switched on, agent layer skills, and detected local folders.
pub fn list(state: &Path) -> Result<Value> {
    Ok(list_with_detected(state, &discover_local_folders()))
}

pub fn sync_with(state: &Path, detected: &[DetectedTheme]) -> Result<Value> {
    let mut synced = Vec::new();
    let mut skipped_themes = Vec::new();
    for d in detected {
        if d.skills == 0 {
            continue;
        }
        if d.skills > MAX_SKILLS {
            skipped_themes.push(json!({"theme": d.theme, "skills": d.skills, "limit": MAX_SKILLS}));
            continue;
        }
        synced.push(index(state, &d.theme, &d.folders)?);
    }
    let mut out = list_with_detected(state, detected);
    out["synced"] = json!(synced);
    out["skipped_themes"] = json!(skipped_themes);
    Ok(out)
}

/// `footnote skills sync`: discover local agent skill folders and refresh their theme indexes.
pub fn sync(state: &Path) -> Result<Value> {
    sync_with(state, &discover_local_folders())
}

/// `footnote skills remove <theme>`: deletes the theme's index and documents (never the skills themselves).
pub fn remove(state: &Path, theme: &str) -> Result<Value> {
    check_theme(theme)?;
    let root = dir(state);
    footnote_core::no_links(&root)?;
    let mut removed = false;
    crate::app::reader_pool::evict(&root.join(format!("{theme}.db")));
    let Ok(entries) = fs::read_dir(&root) else {
        return Ok(json!({"removed": false}));
    };
    for e in entries.filter_map(Result::ok) {
        let n = e.file_name().to_string_lossy().into_owned();
        let ours =
            n == theme || n == format!("{theme}.json") || n.starts_with(&format!("{theme}.db"));
        if ours {
            let p = e.path();
            if footnote_core::no_links_leaf_meta(&p)?.is_ok_and(|m| m.is_dir()) {
                fs::remove_dir_all(&p)
            } else {
                fs::remove_file(&p)
            }
            .with_context(|| format!("removing {}", p.display()))?;
            removed = true;
        }
    }
    Ok(json!({"theme": theme, "removed": removed}))
}

/// Themes with both an index and a source map, sorted by name.
pub(crate) fn themes_on(state: &Path) -> Vec<(String, Map<String, Value>)> {
    let root = dir(state);
    let mut out: Vec<_> = fs::read_dir(&root)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter_map(|e| {
            let theme = e
                .file_name()
                .to_string_lossy()
                .strip_suffix(".json")?
                .to_string();
            root.join(format!("{theme}.db")).is_file().then_some(())?;
            let path = e.path();
            let map = footnote_core::stamped::get_or_load(&path, |watch| {
                watch.path(&path);
                read_theme_map(&path)?.context("theme map removed")
            })
            .ok()?;
            Some((theme, (*map).clone()))
        })
        .collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Share of the query's topic words found in `text` (the fetch-on-miss term rule).
fn coverage(query: &str, text: &str) -> f64 {
    let want = footnote_library::miss::terms(query);
    if want.is_empty() {
        return 0.0;
    }
    let text = text.to_lowercase();
    want.iter().filter(|t| text.contains(t.as_str())).count() as f64 / want.len() as f64
}

/// Gate for a skill hit: uses `MEANING_COSINE_GATE` on `dense_cosine` when hybrid search ran, else falls back to
/// `COVERAGE` (40% topic-word coverage) on the whole description (#469).
#[cfg(test)]
pub(crate) fn passes_gate(query: &str, desc: &str, dense_cosine: Option<f64>) -> Option<f64> {
    passes_gate_with(query, desc, dense_cosine, MEANING_COSINE_GATE)
}

/// Gate for a skill hit with an explicit model-calibrated `cosine_gate` (#402).
pub(crate) fn passes_gate_with(
    query: &str,
    desc: &str,
    dense_cosine: Option<f64>,
    cosine_gate: f64,
) -> Option<f64> {
    if let Some(cos) = dense_cosine {
        (cos >= cosine_gate).then_some(cos)
    } else {
        let c = coverage(query, desc);
        (c >= COVERAGE).then_some(c)
    }
}

fn is_log_or_trace_line(trimmed: &str) -> bool {
    let b = trimmed.as_bytes();
    // ISO-like timestamp prefix: YYYY-MM-DD
    let has_date_prefix = b.len() >= 10
        && b[0..4].iter().all(u8::is_ascii_digit)
        && b[4] == b'-'
        && b[5..7].iter().all(u8::is_ascii_digit)
        && b[7] == b'-'
        && b[8..10].iter().all(u8::is_ascii_digit);
    if has_date_prefix {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("[info]")
        || lower.starts_with("[warn]")
        || lower.starts_with("[error]")
        || lower.starts_with("[debug]")
        || lower.starts_with("traceback (most recent call last):")
        || lower.starts_with("error[e")
        || lower.starts_with("caused by:")
        || trimmed.starts_with("at ")
        || trimmed.starts_with("File \"")
        || trimmed.starts_with("--> ")
        || trimmed.starts_with("+++ ")
        || trimmed.starts_with("--- ")
        || trimmed.starts_with("@@ ")
        || trimmed.starts_with("diff --git ")
}

fn is_boilerplate_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "hi" | "hi!"
            | "hello"
            | "hello!"
            | "hey"
            | "thanks"
            | "thanks!"
            | "thank you"
            | "thank you!"
    ) {
        return true;
    }
    // Lead-in headers ending with ':' (e.g. "Context:", "Here is the log:")
    trimmed.ends_with(':') && !trimmed.contains(". ")
}

fn split_sentences(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut start = 0;
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let ch_len = text[i..].chars().next().map_or(1, char::len_utf8);
        let b = bytes[i];
        let is_newline = b == b'\n';
        let is_punct_break = matches!(b, b'.' | b'?' | b'!')
            && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace());
        if is_newline || is_punct_break {
            let end = if is_newline { i } else { i + 1 };
            let seg = text[start..end].trim();
            if !seg.is_empty() {
                out.push(seg);
            }
            start = i + 1;
        }
        i += ch_len;
    }
    let tail = text[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

/// Extracts the task-stating sentence(s) from `prompt` within `max_bytes` (default 500 in the hook), skipping fenced
/// code blocks, quoted/log/stack-trace lines, and boilerplate preambles, then keeping the sentences richest in topic
/// words on valid UTF-8 boundaries (#469).
pub(crate) fn extract_task_query(prompt: &str, max_bytes: usize) -> String {
    if max_bytes == 0 || prompt.trim().is_empty() {
        return String::new();
    }
    let mut prose = String::new();
    let mut in_fence = false;
    for line in prompt.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence
            || trimmed.is_empty()
            || trimmed.starts_with('>')
            || is_log_or_trace_line(trimmed)
        {
            continue;
        }
        if is_boilerplate_line(trimmed) {
            continue;
        }
        if !prose.is_empty() {
            prose.push('\n');
        }
        prose.push_str(trimmed);
    }

    let sentences = split_sentences(&prose);
    if sentences.is_empty() {
        let end = prompt.floor_char_boundary(max_bytes.min(prompt.len()));
        return prompt[..end].trim().to_string();
    }

    let mut scored: Vec<(usize, usize, &str)> = sentences
        .iter()
        .enumerate()
        .map(|(idx, &s)| (footnote_library::miss::terms(s).len(), idx, s))
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let mut chosen: Vec<(usize, &str)> = Vec::new();
    let mut used_bytes = 0usize;
    for (_, idx, s) in &scored {
        let sep = usize::from(!chosen.is_empty());
        if used_bytes + sep + s.len() <= max_bytes {
            chosen.push((*idx, *s));
            used_bytes += sep + s.len();
        }
    }
    if chosen.is_empty() {
        let top = scored[0].2;
        let end = top.floor_char_boundary(max_bytes.min(top.len()));
        return top[..end].trim().to_string();
    }
    chosen.sort_by_key(|(idx, _)| *idx);
    chosen
        .into_iter()
        .map(|(_, s)| s)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Hits read per theme, so an agent skill scoped to another project does not hide this project's top hit.
const HITS_PER_THEME: usize = 5;

/// Suggestions an agent could be seen to skip (its session file was readable) before an unread skill is muted (#448).
pub(crate) const MUTE_AFTER: u64 = 10;

fn mutes_path(state: &Path) -> PathBuf {
    dir(state).join("muted.json")
}

/// Holds the exclusive lock on `muted.json` until dropped, so two writers never lose each other's change.
fn lock_mutes(state: &Path) -> Result<fs::File> {
    let root = dir(state);
    footnote_core::state::ensure_private_dir(&root)?;
    let path = root.join("muted.lock");
    footnote_core::no_links(&path)?;
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

/// `{"muted": {name: time}, "unmuted": {name: time}}`, times in milliseconds since the epoch.
pub(crate) fn mutes(state: &Path) -> Value {
    let path = mutes_path(state);
    if footnote_core::no_links(&path).is_err() {
        return no_mutes();
    }
    footnote_core::stamped::get_or_load(&path, |watch| {
        watch.path(&path);
        if !path.try_exists()? {
            return Ok(no_mutes());
        }
        let v: Value = serde_json::from_slice(&footnote_core::bounded_read(&path)?)?;
        ensure!(v.is_object(), "muted.json is not an object");
        Ok(v)
    })
    .map_or_else(|_| no_mutes(), |v| (*v).clone())
}

fn no_mutes() -> Value {
    json!({"muted": {}, "unmuted": {}})
}

/// [`mutes`] read from disk, for a writer that holds the lock: a cached copy could lose another process's change.
fn read_mutes(state: &Path) -> Value {
    // `bounded_read` walks `no_links` itself.
    footnote_core::bounded_read(&mutes_path(state))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .filter(Value::is_object)
        .unwrap_or_else(no_mutes)
}

use footnote_core::now_ms;

/// Mutes each of `names` that was checked `MUTE_AFTER` times, since it was last unmuted, without a single read (#448).
/// "Checked" suggestions are those made in a session whose file the outcome scan reads, so agents whose files it cannot
/// read never mute a skill. Free: it reads the outcome log only.
#[cfg(test)]
pub(crate) fn mute_unread(state: &Path, names: &[String]) -> Result<Vec<String>> {
    let rows = crate::skill_outcomes::load_rows(state);
    mute_unread_with_rows(state, names, &rows)
}

pub(crate) fn mute_unread_with_rows(
    state: &Path,
    names: &[String],
    rows: &[crate::skill_outcomes::OutcomeRow],
) -> Result<Vec<String>> {
    let _lock = lock_mutes(state)?;
    let mut m = read_mutes(state);
    let todo: Vec<&String> = names
        .iter()
        .filter(|n| m["muted"].get(n.as_str()).is_none())
        .collect();
    if todo.is_empty() {
        return Ok(vec![]);
    }
    let mut counts: std::collections::HashMap<&str, (u64, u64)> = Default::default();
    for v in rows {
        let Some(name) = todo
            .iter()
            .find(|n| v.skill == n.as_str())
            .map(|n| n.as_str())
        else {
            continue;
        };
        let since = m["unmuted"][name].as_u64().unwrap_or(0);
        if v.t <= since {
            continue;
        }
        let c = counts.entry(name).or_default();
        match v.event.as_str() {
            "checked" => c.0 += 1,
            "read" => c.1 += 1,
            _ => {}
        }
    }
    let newly: Vec<String> = counts
        .into_iter()
        .filter(|(_, (checked, read))| *checked >= MUTE_AFTER && *read == 0)
        .map(|(n, _)| n.to_string())
        .collect();
    if !newly.is_empty() {
        for n in &newly {
            m["muted"][n] = json!(now_ms());
        }
        crate::atomic::write_bytes_atomic(&mutes_path(state), &serde_json::to_vec_pretty(&m)?)?;
    }
    Ok(newly)
}

/// `footnote skills unmute <name>`: suggest the skill again; only unread suggestions after now count toward a new mute.
pub fn unmute(state: &Path, name: &str) -> Result<Value> {
    let _lock = lock_mutes(state)?;
    let mut m = read_mutes(state);
    let was = m["muted"]
        .as_object_mut()
        .and_then(|o| o.remove(name))
        .is_some();
    ensure!(was, "`{name}` is not muted");
    m["unmuted"][name] = json!(now_ms());
    crate::atomic::write_bytes_atomic(&mutes_path(state), &serde_json::to_vec_pretty(&m)?)?;
    Ok(json!({"name": name, "muted": false}))
}

/// Skills for a prompt in `project`: each theme's top hit in scope that passes the rule, best coverage first, at most
/// `MAX_SUGGESTED`, minus `seen`. A skill with an agent version for this project or for every project is served from the
/// agent layer (#444). Each is `{name, path, line, theme}`. An unreadable theme is skipped: a suggestion must never block
/// the prompt.
pub fn suggest(state: &Path, query: &str, project: &str, seen: &[String]) -> Vec<Value> {
    suggest_with_models(state, query, project, seen, &[])
}

pub(crate) fn suggest_with_models(
    state: &Path,
    query: &str,
    project: &str,
    seen: &[String],
    models: &[PathBuf],
) -> Vec<Value> {
    let extracted = extract_task_query(query, 500);
    let query = extracted.as_str();
    if query.is_empty() {
        return vec![];
    }
    let filters = crate::records::Filters::default();
    let cosine_gate = crate::models::calibrated_skill_gate(models);
    // Read once for every theme; a model that cannot be read leaves them all lexical.
    let resolved = models
        .iter()
        .map(|m| footnote_search::semantic::resolve(m))
        .collect::<Result<Vec<_>>>()
        .ok()
        .filter(|r| !r.is_empty());
    let mut picks: Vec<(f64, Value)> = vec![];
    let muted = mutes(state);
    for (theme, map) in themes_on(state) {
        let db = dir(state).join(format!("{theme}.db"));
        let Ok(hits) = crate::app::reader_pool::open(&db).and_then(|c| {
            let lexical = || crate::app::search(&c, query, HITS_PER_THEME, &filters);
            match &resolved {
                Some(models) => footnote_search::semantic::search_resolved(
                    &c,
                    query,
                    HITS_PER_THEME,
                    &filters,
                    models,
                )
                .or_else(|_| lexical()),
                None => lexical(),
            }
        }) else {
            continue;
        };
        // A muted skill (#448) is passed over, so the theme's next hit can still be suggested.
        let in_scope = |skill: &Value| {
            skill["scope"]
                .as_str()
                .is_none_or(|s| s == "global" || s == project)
                && skill["name"]
                    .as_str()
                    .is_none_or(|n| !muted["muted"].get(n).is_some())
        };
        let Some((hit, skill)) = hits["results"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|hit| {
                let stem = Path::new(hit["path"].as_str().unwrap_or_default())
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                map.get(&stem).filter(|s| in_scope(s)).map(|s| (hit, s))
            })
        else {
            continue;
        };
        let desc = skill["description"].as_str().unwrap_or_default();
        let name = skill["name"].as_str().unwrap_or_default().to_string();
        if let Some(score) =
            passes_gate_with(query, desc, hit["dense_cosine"].as_f64(), cosine_gate)
            && !seen.contains(&name)
            && !picks.iter().any(|(_, p)| p["name"] == name)
        {
            let line: String = desc.chars().take(160).collect();
            let mut pick =
                json!({"name": name, "path": skill["path"], "line": line, "theme": theme});
            if let Some((path, scope, revision)) =
                crate::agent_skills::serving(state, &name, project)
            {
                pick["path"] = json!(path);
                pick["theme"] = json!(crate::agent_skills::THEME);
                // The outcome log attributes what follows to this revision, for its trial (#447).
                pick["scope"] = json!(scope);
                pick["revision"] = json!(revision);
            }
            picks.push((score, pick));
        }
    }
    picks.sort_by(|a, b| b.0.total_cmp(&a.0));
    picks
        .into_iter()
        .take(MAX_SUGGESTED)
        .map(|(_, v)| v)
        .collect()
}

/// The hook's lines for the suggested skills; empty when none.
pub fn render(skills: &[Value]) -> String {
    if skills.is_empty() {
        return String::new();
    }
    let mut out = String::from("Skills that may fit this prompt (load one only if it does):");
    for s in skills {
        out.push_str(&format!(
            "\n- {} ({}): {}",
            s["name"].as_str().unwrap_or_default(),
            s["path"].as_str().unwrap_or_default(),
            s["line"].as_str().unwrap_or_default()
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_reads_folded_and_quoted_descriptions() {
        let t = "---\nname: css-transitions\ndescription: >-\n  Add CSS transitions\n  to dropdowns.\nlicense: MIT\n---\nbody";
        assert_eq!(
            front_matter(t),
            Some((
                "css-transitions".into(),
                "Add CSS transitions to dropdowns.".into()
            ))
        );
        let t = "---\r\nname: \"sql\"\r\ndescription: 'Write SQL queries.'\r\n---\r\n";
        assert_eq!(
            front_matter(t),
            Some(("sql".into(), "Write SQL queries.".into()))
        );
        assert_eq!(front_matter("---\nname: x\n---\n"), None);
        assert_eq!(front_matter("no front matter"), None);
    }

    #[test]
    fn scan_skips_oversized_skill_files() {
        let t = tempfile::tempdir().unwrap();
        let dir = t.path().join("big");
        fs::create_dir_all(&dir).unwrap();
        let mut body = b"---\nname: big\ndescription: Too big.\n---\n".to_vec();
        body.resize(footnote_core::MAX_FILE as usize + 1, b'x');
        fs::write(dir.join("SKILL.md"), body).unwrap();
        let (found, skipped) = collect_skill_entries(&[t.path().to_path_buf()]).unwrap();
        assert!(found.is_empty(), "oversized SKILL.md was read");
        assert_eq!(skipped, 1);
    }

    #[test]
    fn scan_skips_symlinked_skill_files() {
        let t = tempfile::tempdir().unwrap();
        let outside = t.path().join("outside.md");
        fs::write(&outside, "---\nname: linked\ndescription: Linked.\n---\n").unwrap();
        let root = t.path().join("root");
        fs::create_dir_all(root.join("linked")).unwrap();
        let link = root.join("linked").join("SKILL.md");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        #[cfg(windows)]
        if std::os::windows::fs::symlink_file(&outside, &link).is_err() {
            return; // no symlink privilege on this machine
        }
        let (found, _) = collect_skill_entries(&[root]).unwrap();
        assert!(found.is_empty(), "{found:?}");
    }

    /// The folder the user names may itself be a link (a dotfiles setup); links under it are not followed.
    #[test]
    fn scan_reads_skills_under_a_linked_root_folder() {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("real");
        fs::create_dir_all(real.join("one")).unwrap();
        fs::write(
            real.join("one").join("SKILL.md"),
            "---\nname: one\ndescription: One.\n---\n",
        )
        .unwrap();
        let link = t.path().join("link");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &link).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .args([&link, &real])
                .output()
                .unwrap()
                .status
                .success()
        );
        let (found, skipped) = collect_skill_entries(std::slice::from_ref(&link)).unwrap();
        assert_eq!((found.len(), skipped), (1, 0));
        assert_eq!(
            found["one"]["path"],
            json!(link.join("one").join("SKILL.md"))
        );
    }

    #[test]
    fn coverage_counts_topic_words() {
        assert_eq!(
            coverage(
                "add a dropdown transition",
                "Add CSS transitions to a dropdown"
            ),
            1.0
        );
        assert_eq!(coverage("fix the login bug", "CSS transitions"), 0.0);
    }

    #[test]
    fn suggest_checks_full_description_past_500_chars() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let skill_dir = state.join("curated").join("long-desc");
        fs::create_dir_all(&skill_dir).unwrap();
        let prefix = "General workflow notes and background guidance. ".repeat(12);
        assert!(prefix.len() > 500);
        let desc =
            format!("{prefix}Use when debugging websocket hibernation alarms in Durable Objects.");
        fs::write(
            skill_dir.join("SKILL.md"),
            format!("---\nname: long-desc\ndescription: >-\n  {desc}\n---\nbody\n"),
        )
        .unwrap();
        index(state, "cloud", &[state.join("curated")]).unwrap();

        let picked = suggest(state, "debugging websocket hibernation alarms", "proj", &[]);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0]["name"], "long-desc");
    }

    #[test]
    fn extract_task_query_skips_code_logs_and_preambles() {
        let prompt = concat!(
            "Hi!\n",
            "Here is the server log:\n",
            "2026-11-24T18:10:02Z ERROR assertion failed: modal remained closed\n",
            ">   at tests/modal.mjs:44:12\n",
            "```css\n",
            ".dropdown { display: none; }\n",
            "```\n",
            "Add production-ready CSS transitions for dropdowns and panel reveals."
        );
        let q = extract_task_query(prompt, 500);
        assert_eq!(
            q,
            "Add production-ready CSS transitions for dropdowns and panel reveals."
        );
    }

    #[test]
    fn extract_task_query_picks_richest_sentences_within_budget_and_utf8() {
        let long_intro = "Okay. ";
        let filler = "This is a minor note. ";
        let task = "Implement Cloudflare Turnstile bot verification in our frontend form and server-side Siteverify handler.";
        let prompt = format!("{long_intro}{filler}{task} Café 🚀.");
        let q = extract_task_query(&prompt, task.len() + 12);
        assert!(q.contains("Cloudflare Turnstile bot verification"));
        assert!(q.len() <= task.len() + 12);

        // Multi-byte UTF-8 boundary truncation when single sentence exceeds max_bytes
        let utf8 = "é".repeat(30);
        let truncated = extract_task_query(&utf8, 7);
        assert!(truncated.len() <= 7);
        assert_eq!(truncated, "ééé");
        assert_eq!(extract_task_query("", 500), "");
        assert_eq!(extract_task_query("hello", 0), "");
    }

    #[test]
    fn passes_gate_uses_meaning_cosine_when_present_and_lexical_fallback_otherwise() {
        assert_eq!(passes_gate("anything", "unrelated", Some(0.65)), Some(0.65));
        assert_eq!(
            passes_gate("css transitions", "css transitions", Some(0.64)),
            None
        );
        assert_eq!(
            passes_gate(
                "add dropdown transition",
                "Add CSS transitions to a dropdown",
                None
            ),
            Some(1.0)
        );
        assert_eq!(passes_gate("fix login bug", "CSS transitions", None), None);
        assert_eq!(
            passes_gate_with("anything", "unrelated", Some(0.52), 0.52),
            Some(0.52)
        );
        assert_eq!(
            passes_gate_with("anything", "unrelated", Some(0.51), 0.52),
            None
        );
    }

    #[test]
    fn suggest_extracts_task_after_long_code_block() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let skill_dir = state.join("curated").join("css-fade");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: css-fade\ndescription: Add smooth CSS transitions to dropdowns and panels.\n---\nbody\n",
        )
        .unwrap();
        index(state, "ui", &[state.join("curated")]).unwrap();

        let code = ".row { padding: 8px; margin: 4px; color: red; }\n".repeat(20);
        let prompt = format!(
            "Here is our current stylesheet:\n```css\n{code}```\nAdd smooth CSS transitions to dropdowns and panels."
        );
        assert!(prompt.len() > 500);
        let picked = suggest(state, &prompt, "proj", &[]);
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0]["name"], "css-fade");
    }

    #[test]
    fn suggest_with_models_falls_back_to_lexical_when_unembedded() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let skill_dir = state.join("curated").join("css-fade");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: css-fade\ndescription: Add smooth CSS transitions to dropdowns and panels.\n---\nbody\n",
        )
        .unwrap();
        index(state, "ui", &[state.join("curated")]).unwrap();

        let picked = suggest_with_models(
            state,
            "Add smooth CSS transitions to dropdowns",
            "proj",
            &[],
            &[PathBuf::from("nonexistent-model")],
        );
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0]["name"], "css-fade");
    }

    #[test]
    fn discover_and_sync_skip_hidden_dirs_and_group_local_folders() {
        let t = tempfile::tempdir().unwrap();
        let home = t.path().join("home");
        let state = t.path().join("state");
        let write_skill = |base: &Path, name: &str| {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("SKILL.md"),
                format!("---\nname: {name}\ndescription: Help with {name}.\n---\n"),
            )
            .unwrap();
        };
        write_skill(&home.join(".claude/skills"), "ui-review");
        // Hidden .replaced-* dirs must be ignored completely.
        write_skill(&home.join(".claude/skills/.replaced-123"), "stale-skill");
        write_skill(&home.join(".codex/skills"), "rust-perf");
        write_skill(&home.join(".agents/skills"), "cloud-deploy");
        write_skill(
            &home.join(".t3/userdata/providers/antigravity/prof1/config/skills"),
            "agy-helper",
        );

        let detected = discover_in(&home);
        let names: Vec<&str> = detected.iter().map(|d| d.theme.as_str()).collect();
        assert_eq!(names, ["claude-codex", "agents", "antigravity"]);
        assert_eq!(detected[0].skills, 2);

        let before = list_with_detected(&state, &detected);
        assert_eq!(before["themes"].as_array().unwrap().len(), 0);
        assert_eq!(before["detected"].as_array().unwrap().len(), 3);
        assert_eq!(before["detected"][0]["indexed"], false);

        let after = sync_with(&state, &detected).unwrap();
        assert_eq!(after["synced"].as_array().unwrap().len(), 3);
        assert_eq!(after["themes"].as_array().unwrap().len(), 3);
        assert_eq!(after["detected"][0]["indexed"], true);
    }

    #[test]
    fn mute_unread_hysteresis_unmute_and_read_reset() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let log = crate::skill_outcomes::log_path(state);
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let skill = vec!["css-transitions".to_string()];

        // Unreadable / non-checked events never trigger a mute even past MUTE_AFTER.
        let non_checked: String = (1..=12)
            .map(|i| {
                format!(
                    "{}\n",
                    json!({"skill": "css-transitions", "event": "suggested", "t": i})
                )
            })
            .collect();
        fs::write(&log, &non_checked).unwrap();
        assert!(mute_unread(state, &skill).unwrap().is_empty());
        assert!(mutes(state)["muted"].get("css-transitions").is_none());

        // 9 checked unread suggestions do not mute yet; the 10th does.
        let mut rows = String::new();
        for i in 1..MUTE_AFTER {
            rows.push_str(&format!(
                "{}\n",
                json!({"skill": "css-transitions", "event": "checked", "t": i})
            ));
        }
        fs::write(&log, &rows).unwrap();
        assert!(mute_unread(state, &skill).unwrap().is_empty());

        rows.push_str(&format!(
            "{}\n",
            json!({"skill": "css-transitions", "event": "checked", "t": MUTE_AFTER})
        ));
        fs::write(&log, &rows).unwrap();
        assert_eq!(mute_unread(state, &skill).unwrap(), skill);
        assert!(mutes(state)["muted"].get("css-transitions").is_some());

        // Unmute clears the mute and records a high-water timestamp; old unread rows no longer re-mute.
        unmute(state, "css-transitions").unwrap();
        assert!(mutes(state)["muted"].get("css-transitions").is_none());
        let since = mutes(state)["unmuted"]["css-transitions"].as_u64().unwrap();
        assert!(mute_unread(state, &skill).unwrap().is_empty());

        // A single read after unmute keeps the skill unmuted even after 12 more unread checks.
        rows.push_str(&format!(
            "{}\n",
            json!({"skill": "css-transitions", "event": "read", "t": since + 1})
        ));
        for i in 2..=13 {
            rows.push_str(&format!(
                "{}\n",
                json!({"skill": "css-transitions", "event": "checked", "t": since + i})
            ));
        }
        fs::write(&log, &rows).unwrap();
        assert!(mute_unread(state, &skill).unwrap().is_empty());
        assert!(mutes(state)["muted"].get("css-transitions").is_none());
    }

    #[test]
    fn upsert_and_remove_theme_doc_refuse_malformed_or_unreadable_map() {
        let t = tempfile::tempdir().unwrap();
        let state = t.path();
        let curated = state.join("curated");
        let skill_dir = curated.join("demo-skill");
        fs::create_dir_all(&skill_dir).unwrap();
        fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo-skill\ndescription: Demo skill description.\n---\nbody\n",
        )
        .unwrap();
        index(state, "demo", &[curated]).unwrap();

        let root = dir(state);
        let docs = root.join("demo");
        let db = root.join("demo.db");
        let map_path = root.join("demo.json");
        let doc_path = docs.join("demo-skill.md");
        let entry = json!({
            "name": "other-skill",
            "path": skill_dir.join("SKILL.md"),
            "description": "Other skill description."
        });

        for bad in [b"{not valid json".as_slice(), b"[]".as_slice()] {
            fs::write(&map_path, bad).unwrap();
            let upsert_err = upsert_theme_doc(state, "demo", &docs, "other-skill", &entry);
            assert!(
                upsert_err.is_err(),
                "upsert must fail on malformed map {:?}",
                String::from_utf8_lossy(bad)
            );
            assert_eq!(fs::read(&map_path).unwrap(), bad);
            assert!(db.is_file());
            assert!(doc_path.is_file());

            let remove_err = remove_theme_doc(state, "demo", &docs, "demo-skill");
            assert!(
                remove_err.is_err(),
                "remove must fail on malformed map {:?}",
                String::from_utf8_lossy(bad)
            );
            assert_eq!(fs::read(&map_path).unwrap(), bad);
            assert!(db.is_file());
            assert!(doc_path.is_file());
        }

        // Unreadable (oversized) map fails bounded_read and must not be overwritten or cleared.
        {
            let f = fs::File::create(&map_path).unwrap();
            f.set_len(footnote_core::MAX_FILE + 1).unwrap();
        }
        assert!(upsert_theme_doc(state, "demo", &docs, "other-skill", &entry).is_err());
        assert!(remove_theme_doc(state, "demo", &docs, "demo-skill").is_err());
        assert_eq!(
            fs::metadata(&map_path).unwrap().len(),
            footnote_core::MAX_FILE + 1
        );
        assert!(db.is_file());
        assert!(doc_path.is_file());

        // Windows sharing violation exercises a genuine OS read error (non-NotFound io::Error).
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            fs::write(&map_path, br#"{"demo-skill":{"name":"demo-skill"}}"#).unwrap();
            let _locked = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .share_mode(0)
                .open(&map_path)
                .unwrap();
            assert!(upsert_theme_doc(state, "demo", &docs, "other-skill", &entry).is_err());
            assert!(remove_theme_doc(state, "demo", &docs, "demo-skill").is_err());
            drop(_locked);
            assert_eq!(
                fs::read(&map_path).unwrap(),
                br#"{"demo-skill":{"name":"demo-skill"}}"#
            );
            assert!(db.is_file());
            assert!(doc_path.is_file());
        }

        // Genuine NotFound still returns Ok(false) so callers can rebuild safely.
        fs::remove_file(&map_path).unwrap();
        assert!(!upsert_theme_doc(state, "demo", &docs, "other-skill", &entry).unwrap());
        assert!(!remove_theme_doc(state, "demo", &docs, "demo-skill").unwrap());
    }

    #[test]
    fn file_stem_separates_uppercase_from_lowercase_and_keeps_lowercase_plain() {
        assert_eq!(file_stem("deploy"), "deploy");
        let upper = file_stem("Deploy");
        let all_upper = file_stem("DEPLOY");
        assert!(upper.starts_with("Deploy-") && upper.len() == "Deploy-".len() + 8);
        assert_ne!(upper, file_stem("deploy"));
        assert_ne!(upper.to_ascii_lowercase(), file_stem("deploy"));
        assert_ne!(upper.to_ascii_lowercase(), all_upper.to_ascii_lowercase());
    }
}
