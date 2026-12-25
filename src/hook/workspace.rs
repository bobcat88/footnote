#[cfg(feature = "code")]
use std::path::Path;
#[cfg(all(not(feature = "code"), feature = "library"))]
use std::path::Path;

#[cfg(feature = "code")]
pub(super) const WORKSPACE_CAPABILITIES_SCORE: f64 = 0.74;
#[cfg(feature = "code")]
pub(super) const MAX_WORKSPACE_CAPABILITY_BYTES: usize = 640;
#[cfg(feature = "code")]
pub(super) const MAX_WORKSPACE_DOC_SITES: usize = 6;
#[cfg(any(feature = "code", feature = "library"))]
pub(super) const MAX_WORKSPACE_DOC_SITE_CHARS: usize = 32;

#[cfg(any(feature = "code", feature = "library"))]
#[must_use]
pub(super) fn product_enabled(state: &Path, product: &str) -> bool {
    footnote_core::config::policy_bool_switch(state, &format!("{product}.enabled"), true)
}

#[cfg(feature = "code")]
pub(crate) struct CodeGraphSummary {
    pub(super) origin: String,
    pub(super) files: usize,
    pub(super) blocks: usize,
    pub(super) symbols: usize,
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn code_block_depth2(path: &str) -> std::borrow::Cow<'_, str> {
    let mut seps = path.match_indices(['/', '\\']);
    let Some((first, _)) = seps.next() else {
        return std::borrow::Cow::Borrowed(".");
    };
    let end = seps.next().map_or(first, |(second, _)| second);
    let prefix = &path[..end];
    if prefix.is_empty() {
        std::borrow::Cow::Borrowed(".")
    } else if prefix.contains('\\') {
        std::borrow::Cow::Owned(prefix.replace('\\', "/"))
    } else {
        std::borrow::Cow::Borrowed(prefix)
    }
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn noun_count(n: usize, singular: &str, plural: &str) -> String {
    if n == 1 {
        format!("1 {singular}")
    } else {
        format!("{n} {plural}")
    }
}

#[cfg(all(feature = "code", feature = "library"))]
#[must_use]
pub(super) fn probe_cached_docs(state: &Path, main_root: &Path) -> Vec<String> {
    if !product_enabled(state, "library") || main_root.as_os_str().is_empty() || !main_root.is_dir()
    {
        return Vec::new();
    }
    let entries = crate::docs::entries(state);
    if entries.is_empty() {
        return Vec::new();
    }
    let libs = crate::stack::manifest_libs(main_root);
    if libs.is_empty() {
        return Vec::new();
    }
    crate::docs::ready_matching_sites_from(state, &entries, &libs)
}

#[cfg(any(feature = "code", feature = "library"))]
#[must_use]
pub(super) fn sanitize_doc_site(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, ';' | '(' | ')'))
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() > MAX_WORKSPACE_DOC_SITE_CHARS {
        let mut s: String = trimmed
            .chars()
            .take(MAX_WORKSPACE_DOC_SITE_CHARS.saturating_sub(1))
            .collect();
        s.push('…');
        Some(s)
    } else {
        Some(trimmed.to_string())
    }
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn format_workspace_capabilities(
    code: Option<&CodeGraphSummary>,
    docs_sites: &[String],
) -> Option<String> {
    let code_part = code.map(|cg| {
        format!(
            "Code Graph ({}, {}, {}, {}; batch via footnote_code(target=[...]))",
            cg.origin,
            noun_count(cg.files, "file", "files"),
            noun_count(cg.blocks, "block", "blocks"),
            noun_count(cg.symbols, "symbol", "symbols"),
        )
    });

    let unique_sites: Vec<String> = docs_sites
        .iter()
        .filter_map(|s| sanitize_doc_site(s))
        .collect::<std::collections::BTreeSet<String>>()
        .into_iter()
        .collect();

    let prefix = "Footnote workspace: ";
    let suffix = ".";
    let code_overhead = code_part.as_ref().map_or(0, |c| c.len() + 2);
    let docs_wrapper_len = "cached Library docs (; use footnote_recall(all=true))".len();
    let max_inner_bytes = MAX_WORKSPACE_CAPABILITY_BYTES
        .saturating_sub(prefix.len() + code_overhead + docs_wrapper_len + suffix.len());

    let docs_part = if unique_sites.is_empty() {
        None
    } else {
        let total = unique_sites.len();
        let mut shown: Vec<&str> = Vec::new();
        let mut cur_len = 0usize;
        for (idx, site) in unique_sites
            .iter()
            .take(MAX_WORKSPACE_DOC_SITES)
            .enumerate()
        {
            let omitted_after = total - (idx + 1);
            let tail_len = if omitted_after > 0 {
                format!(" +{omitted_after} more").len()
            } else {
                0
            };
            let sep_len = if shown.is_empty() { 0 } else { 2 };
            if cur_len + sep_len + site.len() + tail_len <= max_inner_bytes {
                cur_len += sep_len + site.len();
                shown.push(site.as_str());
            } else {
                break;
            }
        }
        let inner = if shown.is_empty() {
            let summary = format!("{total} sites");
            (summary.len() <= max_inner_bytes).then_some(summary)
        } else if shown.len() < total {
            let omitted = total - shown.len();
            Some(format!("{} +{omitted} more", shown.join(", ")))
        } else {
            Some(shown.join(", "))
        };
        inner.map(|list| format!("cached Library docs ({list}; use footnote_recall(all=true))"))
    };

    let mut parts: Vec<String> = Vec::with_capacity(2);
    if let Some(c) = code_part {
        parts.push(c);
    }
    if let Some(d) = docs_part {
        parts.push(d);
    }
    if parts.is_empty() {
        return None;
    }
    let line = format!("{prefix}{}{suffix}", parts.join("; "));
    if line.len() > MAX_WORKSPACE_CAPABILITY_BYTES {
        return None;
    }
    debug_assert!(!line.contains('\n') && !line.contains('\r'));
    Some(line)
}

#[cfg(feature = "code")]
fn collect_orientation_parts(main_root: &Path, repo: Option<&super::git::Repo>) -> Vec<String> {
    let mut parts = Vec::with_capacity(5);
    if let Some((ig, items)) = load_root_snapshot(main_root) {
        let tree = layout_depth2_entries_from(&ig, &items);
        // `top:` keeps only entries `tree:` does not already list (#613).
        if let Some(top) = top_level_entries_from(&items, tree.as_deref().unwrap_or_default()) {
            parts.push(format!("top: {top}"));
        }
        if let Some(tree) = tree {
            parts.push(format!("tree: {tree}"));
        }
    }
    if let Some(layout) = runtime_layout_cue(main_root) {
        parts.push(format!("layout: {layout}"));
    }
    let branch = match repo {
        Some(super::git::Repo::Read(facts)) => facts.head.prompt_branch().map(str::to_string),
        Some(_) => None,
        None => match super::git::read_repo(&main_root.to_string_lossy()) {
            super::git::Repo::Read(facts) => facts.head.prompt_branch().map(str::to_string),
            _ => None,
        },
    };
    if let Some(branch) = branch {
        parts.push(format!("git: {branch}"));
    }
    if let Some(scripts) = manifest_scripts(main_root) {
        parts.push(format!("scripts: {scripts}"));
    }
    parts
}

#[cfg(feature = "code")]
fn is_real_nonlink_file(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_file())
}

#[cfg(feature = "code")]
fn is_real_nonlink_dir(path: &Path) -> bool {
    footnote_core::no_links(path).is_ok()
        && std::fs::symlink_metadata(path)
            .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_dir())
}

#[cfg(feature = "code")]
fn has_python_src_layout(main_root: &Path) -> bool {
    let pyproject = main_root.join("pyproject.toml");
    let py_src = main_root.join("src");
    if !is_real_nonlink_file(&pyproject) || !is_real_nonlink_dir(&py_src) {
        return false;
    }
    let Ok(entries) = std::fs::read_dir(&py_src) else {
        return false;
    };
    for entry in entries.flatten().take(64) {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        let path = entry.path();
        if footnote_core::no_links(&path).is_err() {
            continue;
        }
        if ft.is_file()
            && entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.ends_with(".py"))
        {
            return true;
        }
        if ft.is_dir() && is_real_nonlink_file(&path.join("__init__.py")) {
            return true;
        }
    }
    false
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn runtime_layout_cue(main_root: &Path) -> Option<String> {
    const MAX_CARGO_PROBE_BYTES: u64 = 64 * 1024;
    if main_root.as_os_str().is_empty() || !is_real_nonlink_dir(main_root) {
        return None;
    }
    let mut cues: Vec<&'static str> = Vec::with_capacity(3);
    if has_python_src_layout(main_root) {
        cues.push("py: src/ (PYTHONPATH=src)");
    }
    let cargo = main_root.join("Cargo.toml");
    if is_real_nonlink_file(&cargo)
        && std::fs::metadata(&cargo).is_ok_and(|m| m.len() <= MAX_CARGO_PROBE_BYTES)
        && let Ok(text) = std::fs::read_to_string(&cargo)
        && text.lines().any(|line| {
            let t = line.trim();
            t == "[workspace]" || t.starts_with("[workspace]") || t.starts_with("[workspace.")
        })
    {
        cues.push("rust: workspace");
    }
    if is_real_nonlink_file(&main_root.join("go.work")) {
        cues.push("go: workspace");
    }
    (!cues.is_empty()).then(|| cues.join(", "))
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn probe_workspace_capabilities_with_code(
    state: &Path,
    main_root: &Path,
    code: Option<&CodeGraphSummary>,
    repo: Option<&super::git::Repo>,
) -> Option<String> {
    #[cfg(feature = "library")]
    let docs = probe_cached_docs(state, main_root);
    #[cfg(not(feature = "library"))]
    let docs: Vec<String> = {
        let _ = state;
        Vec::new()
    };
    let mut line = format_workspace_capabilities(code, &docs)?;
    for part in collect_orientation_parts(main_root, repo) {
        let candidate = format!("{}; {part}.", line.trim_end_matches('.'));
        if candidate.len() <= MAX_WORKSPACE_CAPABILITY_BYTES {
            line = candidate;
        }
    }
    Some(line)
}

#[cfg(feature = "code")]
#[must_use]
pub(super) fn probe_cold_workspace_orientation_with_repo(
    main_root: &Path,
    repo: Option<&super::git::Repo>,
) -> Option<String> {
    if main_root.as_os_str().is_empty() || !main_root.is_dir() {
        return None;
    }
    let mut line = String::new();
    for part in collect_orientation_parts(main_root, repo) {
        let candidate = if line.is_empty() {
            format!("Footnote workspace: {part}.")
        } else {
            format!("{}; {part}.", line.trim_end_matches('.'))
        };
        if candidate.len() <= MAX_WORKSPACE_CAPABILITY_BYTES {
            line = candidate;
        }
    }
    (!line.is_empty()).then_some(line)
}

#[cfg(all(test, feature = "code"))]
#[must_use]
pub(super) fn probe_cold_workspace_orientation(main_root: &Path) -> Option<String> {
    probe_cold_workspace_orientation_with_repo(main_root, None)
}

#[cfg(feature = "code")]
pub(super) fn manifest_scripts(root: &Path) -> Option<String> {
    const MAX_MANIFEST_READ: usize = 16 * 1024;
    let pkg = root.join("package.json");
    if footnote_core::no_links(&pkg).is_ok()
        && let Ok(meta) = std::fs::metadata(&pkg)
        && meta.is_file()
        && meta.len() <= MAX_MANIFEST_READ as u64
        && let Ok(text) = std::fs::read_to_string(&pkg)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(obj) = val["scripts"].as_object()
    {
        let mut names: Vec<&str> = obj
            .keys()
            .map(String::as_str)
            .filter(|name| super::is_prompt_name(name, b":"))
            .take(6)
            .collect();
        names.sort_unstable();
        if !names.is_empty() {
            return Some(names.join(", "));
        }
    }
    let mk = root.join("Makefile");
    if footnote_core::no_links(&mk).is_ok()
        && let Ok(meta) = std::fs::metadata(&mk)
        && meta.is_file()
        && meta.len() <= MAX_MANIFEST_READ as u64
        && let Ok(text) = std::fs::read_to_string(&mk)
    {
        let mut targets = Vec::new();
        for l in text.lines() {
            if l.starts_with([' ', '\t', '#', '.']) || l.contains('=') {
                continue;
            }
            if let Some((t, _)) = l.split_once(':') {
                let t = t.trim();
                if super::is_prompt_name(t, b"") && !targets.contains(&t) {
                    targets.push(t);
                    if targets.len() >= 6 {
                        break;
                    }
                }
            }
        }
        if !targets.is_empty() {
            return Some(targets.join(", "));
        }
    }
    None
}

#[cfg(feature = "code")]
struct RootEntry {
    name: String,
    path: std::path::PathBuf,
    is_dir: bool,
}

#[cfg(feature = "code")]
fn is_safe_child(entry: &std::fs::DirEntry, ft: &std::fs::FileType) -> bool {
    if ft.is_symlink() {
        return false;
    }
    #[cfg(windows)]
    {
        // On Windows, `DirEntry::file_type` alone may not catch directory junctions/reparse points;
        // check leaf symlink_metadata without re-walking verified ancestor directories.
        std::fs::symlink_metadata(entry.path()).is_ok_and(|m| !footnote_core::is_link_meta(&m))
    }
    #[cfg(not(windows))]
    {
        let _ = entry;
        true
    }
}

#[cfg(feature = "code")]
fn load_root_snapshot(root: &Path) -> Option<(ignore::gitignore::Gitignore, Vec<RootEntry>)> {
    footnote_core::no_links(root).ok()?;
    let ig = load_root_footnote_ignore_verified(root);
    let entries = std::fs::read_dir(root).ok()?;
    let mut items = Vec::new();
    for e in entries.flatten() {
        let Ok(name) = e.file_name().into_string() else {
            continue;
        };
        if is_layout_skipped_name(&name) || !super::is_prompt_name(&name, b"") {
            continue;
        }
        let Ok(ft) = e.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir();
        if !(is_dir || ft.is_file()) || !is_safe_child(&e, &ft) {
            continue;
        }
        if ig.matched_path_or_any_parents(&name, is_dir).is_ignore() {
            continue;
        }
        items.push(RootEntry {
            name,
            path: e.path(),
            is_dir,
        });
    }
    Some((ig, items))
}

#[cfg(feature = "code")]
fn top_level_entries_from(items: &[RootEntry], tree: &str) -> Option<String> {
    let mut names: Vec<String> = items
        .iter()
        .filter_map(|item| {
            let covered = item.is_dir
                && (tree.starts_with(&format!("{}/(", item.name))
                    || tree.contains(&format!(", {}/(", item.name)));
            if covered {
                return None;
            }
            Some(if item.is_dir {
                format!("{}/", item.name)
            } else {
                item.name.clone()
            })
        })
        .collect();
    names.sort_by(|a, b| {
        (!a.ends_with('/'))
            .cmp(&!b.ends_with('/'))
            .then_with(|| a.cmp(b))
    });
    names.truncate(12);
    if names.is_empty() {
        None
    } else {
        Some(names.join(", "))
    }
}

#[cfg(all(test, feature = "code"))]
pub(super) fn top_level_entries(root: &Path, tree: &str) -> Option<String> {
    let (_, items) = load_root_snapshot(root)?;
    top_level_entries_from(&items, tree)
}

#[cfg(feature = "code")]
const MAX_LAYOUT_TREE_BYTES: usize = 260;

#[cfg(feature = "code")]
fn is_layout_skipped_name(name: &str) -> bool {
    name.starts_with('.')
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "target" | "node_modules" | "__pycache__" | "dist" | "build" | "venv"
        )
}

#[cfg(feature = "code")]
fn load_root_footnote_ignore_verified(root: &Path) -> ignore::gitignore::Gitignore {
    let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
    let _ = builder.case_insensitive(cfg!(any(windows, target_os = "macos")));
    let ig_file = root.join(".footnoteignore");
    if std::fs::symlink_metadata(&ig_file)
        .is_ok_and(|m| !footnote_core::is_link_meta(&m) && m.is_file())
    {
        let _ = builder.add(ig_file);
    }
    builder
        .build()
        .unwrap_or_else(|_| ignore::gitignore::Gitignore::empty())
}

#[cfg(feature = "code")]
fn layout_depth2_entries_from(
    ig: &ignore::gitignore::Gitignore,
    items: &[RootEntry],
) -> Option<String> {
    let mut top_dirs: Vec<(&str, &Path)> = items
        .iter()
        .filter(|item| item.is_dir)
        .map(|item| (item.name.as_str(), item.path.as_path()))
        .collect();

    top_dirs.sort_by(|a, b| a.0.cmp(b.0));

    let mut segments: Vec<String> = Vec::new();
    let mut used_bytes = 0usize;
    for (raw_dir, dir_path) in top_dirs {
        if segments.len() >= 6 {
            break;
        }
        let Ok(children_iter) = std::fs::read_dir(dir_path) else {
            continue;
        };
        let mut children: Vec<String> = children_iter
            .flatten()
            .filter_map(|e| {
                let raw_child = e.file_name().into_string().ok()?;
                if is_layout_skipped_name(&raw_child) || !super::is_prompt_name(&raw_child, b"") {
                    return None;
                }
                let ft = e.file_type().ok()?;
                let is_dir = ft.is_dir();
                if !(is_dir || ft.is_file()) || !is_safe_child(&e, &ft) {
                    return None;
                }
                let rel = format!("{raw_dir}/{raw_child}");
                if ig.matched_path_or_any_parents(&rel, is_dir).is_ignore() {
                    return None;
                }
                Some(if is_dir {
                    format!("{raw_child}/")
                } else {
                    raw_child
                })
            })
            .collect();

        if children.is_empty() {
            continue;
        }
        children.sort_by(|a, b| {
            (!a.ends_with('/'))
                .cmp(&!b.ends_with('/'))
                .then_with(|| a.cmp(b))
        });

        let total = children.len();
        let shown: Vec<String> = children.into_iter().take(5).collect();
        let mut inner = shown.join(", ");
        if total > 5 {
            inner.push_str(&format!(",+{}", total - 5));
        }
        let seg = format!("{raw_dir}/({inner})");
        let sep = if segments.is_empty() { 0 } else { 2 };
        if used_bytes + sep + seg.len() > MAX_LAYOUT_TREE_BYTES {
            continue;
        }
        used_bytes += sep + seg.len();
        segments.push(seg);
    }

    (!segments.is_empty()).then(|| segments.join(", "))
}

#[cfg(all(test, feature = "code"))]
pub(super) fn layout_depth2_entries(root: &Path) -> Option<String> {
    let (ig, items) = load_root_snapshot(root)?;
    layout_depth2_entries_from(&ig, &items)
}

#[cfg(all(test, any(feature = "code", feature = "library")))]
mod policy_fail_closed_tests {
    use super::product_enabled;

    #[test]
    fn product_enabled_fails_closed_on_policy_and_user_errors() {
        const CHILD: &str = "FOOTNOTE_WORKSPACE_POLICY_FAIL_CLOSED_CHILD";
        if std::env::var_os(CHILD).is_some() {
            let t = tempfile::tempdir().unwrap();
            let state = t.path().join("state");
            std::fs::create_dir_all(&state).unwrap();
            let policy = t.path().join("policy.json");
            // SAFETY: isolated child process with no concurrent env readers.
            unsafe { std::env::set_var("FOOTNOTE_POLICY_FILE", &policy) };

            std::fs::write(&policy, "{}").unwrap();
            assert!(product_enabled(&state, "code"));
            assert!(product_enabled(&state, "library"));

            std::fs::write(
                &policy,
                r#"{"options":{"code.enabled":{"value":false},"library.enabled":{"value":false}}}"#,
            )
            .unwrap();
            std::fs::write(state.join("code.json"), "{broken").unwrap();
            std::fs::write(state.join("library.json"), "{broken").unwrap();
            assert!(!product_enabled(&state, "code"));
            assert!(!product_enabled(&state, "library"));

            std::fs::remove_file(state.join("code.json")).unwrap();
            std::fs::remove_file(state.join("library.json")).unwrap();
            std::fs::write(&policy, "{bad").unwrap();
            assert!(!product_enabled(&state, "code"));
            assert!(!product_enabled(&state, "library"));

            std::fs::write(&policy, "{}").unwrap();
            std::fs::write(state.join("code.json"), "{broken").unwrap();
            assert!(!product_enabled(&state, "code"));
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hook::workspace::policy_fail_closed_tests::product_enabled_fails_closed_on_policy_and_user_errors",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{stdout}");
        assert!(stdout.contains("1 passed"), "{stdout}");
    }
}
