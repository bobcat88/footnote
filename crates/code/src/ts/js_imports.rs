use super::{Deserialize, Lang, PyImport, ReExport, Serialize, c, has_word, rebinds};
use rustc_hash::{FxHashMap, FxHashSet};
use std::path::Path;
use tree_sitter::Node;

/// The project path a relative import points at, without extension: `relative("src/a/b.ts", "../c.js")` is `src/c`.
pub(super) fn relative(from: &str, module: &str) -> Option<String> {
    let joined = normalize_repo_path(dir_of(from), module)?;
    Some(strip_js_ext(&joined).to_string())
}

/// The JS/TS extensions, in the order an extensionless import is tried (TypeScript first, as the compiler does).
pub(crate) const JS_EXTENSIONS: &[&str] = &["ts", "tsx", "js", "jsx", "mts", "cts", "mjs", "cjs"];

/// A relative JS/TS import resolved to a repo file.
#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsImportTarget {
    /// The repo file the specifier names.
    pub file: String,
    /// True when the specifier itself ends in a JS/TS extension (`./a.js`, `./a.ts`), false for `./a` or `./a/`.
    pub wrote_ext: bool,
}

/// Resolve a repo-relative path (already normalized, without leading `.`) against `is_file`, trying exact match,
/// `<stem>.<ext>`, and (when `!wrote_ext`) `<base>/index.<ext>`. Returns `(file, via_index)`.
fn resolve_js_candidate_file(
    base: &str,
    wrote_ext: bool,
    is_file: &impl Fn(&str) -> bool,
) -> Option<(String, bool)> {
    let stem = strip_js_ext(base);
    if !base.is_empty() && is_file(base) {
        return Some((base.to_string(), false));
    }
    for ext in JS_EXTENSIONS {
        if !stem.is_empty() {
            let direct = format!("{stem}.{ext}");
            if is_file(&direct) {
                return Some((direct, false));
            }
        }
        if !wrote_ext {
            let index = if base.is_empty() {
                format!("index.{ext}")
            } else {
                format!("{base}/index.{ext}")
            };
            if is_file(&index) {
                return Some((index, true));
            }
        }
    }
    None
}

/// Resolve the relative specifier `spec` of `importer` to the first repo file `is_file` accepts, trying the specifier as
/// written, then (when it wrote an extension) the same stem with any JS/TS extension (`./a.js` names `a.ts`, as in Node16
/// TypeScript), else `<spec>.<ext>` and `<spec>/index.<ext>`. Bare specifiers (packages, aliases) are not resolved.
#[cfg(test)]
pub(crate) fn resolve_relative_js_import(
    importer: &str,
    spec: &str,
    is_file: impl Fn(&str) -> bool,
) -> Option<JsImportTarget> {
    if !spec.starts_with('.') {
        return None;
    }
    let base = normalize_repo_path(dir_of(importer), spec)?;
    let wrote_ext = strip_js_ext(&base).len() != base.len();
    let (file, _) = resolve_js_candidate_file(&base, wrote_ext, &is_file)?;
    Some(JsImportTarget { file, wrote_ext })
}

/// How a JS/TS import specifier resolved to a workspace file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsImportKind {
    Relative,
    /// Matched `cfg.paths[rule_idx]` target `target_idx` in the nearest `tsconfig.json`/`jsconfig.json`.
    PathsRule {
        rule_idx: usize,
        target_idx: usize,
    },
    /// Matched `compilerOptions.baseUrl`.
    BaseUrl,
}

/// A resolved JS/TS import specifier (relative or `tsconfig`/`jsconfig` alias).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct JsResolvedImport {
    pub file: String,
    pub wrote_ext: bool,
    pub via_index: bool,
    pub kind: JsImportKind,
}

/// Outcome of resolving a JS/TS import specifier with `tsconfig`/`jsconfig` alias support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum JsAliasResolution {
    /// Not a local import matching this config (e.g. external npm package).
    None,
    /// Unambiguously resolved to a single workspace file.
    Resolved(JsResolvedImport),
    /// May reference the target file, but cannot be unambiguously resolved.
    Ambiguous(String),
}
pub(super) const MAX_TSCONFIG_BYTES: usize = 256 * 1024;
pub(super) const MAX_TSCONFIG_EXTENDS_DEPTH: usize = 8;

/// `path` without its JS/TS extension (one of `JS_EXTENSIONS`), else `path` unchanged: `src/a.d.ts` is `src/a.d`.
#[must_use]
pub(crate) fn strip_js_ext(path: &str) -> &str {
    match path.rsplit_once('.') {
        Some((stem, ext)) if JS_EXTENSIONS.contains(&ext) => stem,
        _ => path,
    }
}

pub(crate) fn dir_of(rel: &str) -> &str {
    rel.rsplit_once('/').map_or("", |(d, _)| d)
}

/// `rel` joined onto `base_dir` with `.`/`..` folded, as a repo-relative path; `None` for an absolute or drive-letter path or
/// one that climbs out of the repo.
pub(crate) fn normalize_repo_path(base_dir: &str, rel: &str) -> Option<String> {
    let rel = rel.trim().replace('\\', "/");
    if rel.starts_with('/') {
        return None;
    }
    let b = rel.as_bytes();
    if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
        return None;
    }
    let mut parts: Vec<&str> = if base_dir.is_empty() {
        Vec::new()
    } else {
        base_dir.split('/').filter(|s| !s.is_empty()).collect()
    };
    for seg in rel.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            s => parts.push(s),
        }
    }
    Some(parts.join("/"))
}

/// Strip `//` line comments, `/* */` block comments, and trailing commas outside JSON strings.
pub(super) fn strip_jsonc(input: &str) -> String {
    let input = input.trim_start_matches('\u{feff}');
    let mut no_comments = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    let mut in_string = false;
    let mut escaped = false;
    while let Some(ch) = chars.next() {
        if in_string {
            no_comments.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            no_comments.push(ch);
        } else if ch == '/' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    for c in chars.by_ref() {
                        if c == '\n' {
                            no_comments.push('\n');
                            break;
                        }
                    }
                }
                Some('*') => {
                    chars.next();
                    while let Some(c) = chars.next() {
                        if c == '*' && chars.peek() == Some(&'/') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => no_comments.push(ch),
            }
        } else {
            no_comments.push(ch);
        }
    }

    let mut out = String::with_capacity(no_comments.len());
    in_string = false;
    escaped = false;
    for (idx, ch) in no_comments.char_indices() {
        if in_string {
            out.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        if ch == '"' {
            in_string = true;
            out.push(ch);
        } else if ch == ',' {
            let next_non_ws = no_comments[idx + ch.len_utf8()..]
                .chars()
                .find(|c| !c.is_whitespace());
            if !matches!(next_non_ws, Some('}' | ']')) {
                out.push(ch);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

#[derive(Clone, Debug, Default)]
pub(super) struct PathRule {
    prefix: String,
    suffix: String,
    wildcard: bool,
    paths_base: String,
    targets: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TsConfig {
    base_url: Option<String>,
    paths: Vec<PathRule>,
    /// True when the config file, any `extends` parent, or any `paths` entry could not be fully parsed.
    incomplete: bool,
}

#[derive(Default)]
pub(crate) struct TsConfigMap {
    by_dir: FxHashMap<String, TsConfig>,
}

pub(super) fn load_tsconfigs(root: &Path, all: &[String]) -> TsConfigMap {
    let guard = crate::read::GuardCtx::new(root);
    load_tsconfigs_with_guard(&guard, all)
}

pub(crate) fn load_tsconfigs_with_guard(
    guard: &crate::read::GuardCtx<'_>,
    all: &[String],
) -> TsConfigMap {
    let mut files_by_dir: FxHashMap<String, &str> = FxHashMap::default();
    for rel in all {
        let name = rel.rsplit('/').next().unwrap_or(rel);
        if name == "tsconfig.json" {
            files_by_dir.insert(dir_of(rel).to_string(), rel.as_str());
        } else if name == "jsconfig.json" {
            files_by_dir
                .entry(dir_of(rel).to_string())
                .or_insert(rel.as_str());
        }
    }
    let mut by_dir = FxHashMap::default();
    let mut memo = TsConfigMemo::default();
    for (dir, rel) in files_by_dir {
        let mut visited = FxHashSet::default();
        // A config with no `baseUrl` or `paths` still ends the search: files under it do not use a parent's aliases.
        let cfg = parse_tsconfig_file(guard, rel, 0, &mut visited, &mut memo).unwrap_or(TsConfig {
            base_url: None,
            paths: Vec::new(),
            incomplete: true,
        });
        by_dir.insert(dir, cfg);
    }
    TsConfigMap { by_dir }
}

pub(super) fn resolve_extends_path(
    guard: &crate::read::GuardCtx<'_>,
    from_dir: &str,
    ext: &str,
) -> Option<String> {
    if !ext.starts_with('.') {
        return None;
    }
    let norm = normalize_repo_path(from_dir, ext)?;
    [norm.clone(), format!("{norm}.json")]
        .into_iter()
        .find(|cand| guard.check(cand).is_ok())
}

const MAX_TSCONFIG_MEMO: usize = 256;
const MAX_TSCONFIG_EXTENDS_VISITS: usize = 256;

#[derive(Default)]
pub(super) struct TsConfigMemo {
    /// Complete acyclic results keyed by path; reusable whenever `remaining > subtree_depth`.
    complete: FxHashMap<String, (Option<TsConfig>, usize)>,
    /// Depth-limited acyclic results keyed by `(path, remaining)`.
    depth_limited: FxHashMap<(String, usize), Option<TsConfig>>,
}

#[derive(Default)]
struct ParseOutcome {
    hit_cycle: bool,
    hit_depth: bool,
    hit_budget: bool,
    subtree_depth: usize,
}

pub(super) fn parse_tsconfig_file(
    guard: &crate::read::GuardCtx<'_>,
    rel: &str,
    depth: usize,
    visited: &mut FxHashSet<String>,
    memo: &mut TsConfigMemo,
) -> Option<TsConfig> {
    let mut visits_left = MAX_TSCONFIG_EXTENDS_VISITS;
    let mut outcome = ParseOutcome::default();
    parse_tsconfig_cached(
        guard,
        rel,
        depth,
        visited,
        memo,
        &mut visits_left,
        &mut outcome,
    )
}

fn consume_visit(visits_left: &mut usize, outcome: &mut ParseOutcome) -> bool {
    if *visits_left == 0 {
        outcome.hit_budget = true;
        return false;
    }
    *visits_left -= 1;
    true
}

fn parse_tsconfig_cached(
    guard: &crate::read::GuardCtx<'_>,
    rel: &str,
    depth: usize,
    visited: &mut FxHashSet<String>,
    memo: &mut TsConfigMemo,
    visits_left: &mut usize,
    outcome: &mut ParseOutcome,
) -> Option<TsConfig> {
    if depth >= MAX_TSCONFIG_EXTENDS_DEPTH {
        outcome.hit_depth = true;
        return None;
    }
    if visited.contains(rel) {
        outcome.hit_cycle = true;
        return None;
    }
    if !consume_visit(visits_left, outcome) {
        return None;
    }
    parse_tsconfig_visited(guard, rel, depth, visited, memo, visits_left, outcome)
}

fn parse_tsconfig_visited(
    guard: &crate::read::GuardCtx<'_>,
    rel: &str,
    depth: usize,
    visited: &mut FxHashSet<String>,
    memo: &mut TsConfigMemo,
    visits_left: &mut usize,
    outcome: &mut ParseOutcome,
) -> Option<TsConfig> {
    if depth >= MAX_TSCONFIG_EXTENDS_DEPTH {
        outcome.hit_depth = true;
        return None;
    }
    if visited.contains(rel) {
        outcome.hit_cycle = true;
        return None;
    }

    let remaining = MAX_TSCONFIG_EXTENDS_DEPTH - depth;
    if let Some((cached, subtree_depth)) = memo.complete.get(rel)
        && remaining > *subtree_depth
    {
        outcome.subtree_depth = outcome.subtree_depth.max(*subtree_depth);
        return cached.clone();
    }
    if let Some(cached) = memo.depth_limited.get(&(rel.to_string(), remaining)) {
        outcome.hit_depth = true;
        return cached.clone();
    }
    visited.insert(rel.to_string());
    let mut node_outcome = ParseOutcome::default();
    let res = parse_tsconfig_inner(
        guard,
        rel,
        depth,
        visited,
        memo,
        visits_left,
        &mut node_outcome,
    );
    visited.remove(rel);
    if !node_outcome.hit_cycle
        && !node_outcome.hit_budget
        && memo.complete.len() + memo.depth_limited.len() < MAX_TSCONFIG_MEMO
    {
        if node_outcome.hit_depth {
            memo.depth_limited
                .insert((rel.to_string(), remaining), res.clone());
        } else {
            memo.complete
                .insert(rel.to_string(), (res.clone(), node_outcome.subtree_depth));
        }
    }
    outcome.hit_cycle |= node_outcome.hit_cycle;
    outcome.hit_depth |= node_outcome.hit_depth;
    outcome.hit_budget |= node_outcome.hit_budget;
    outcome.subtree_depth = outcome.subtree_depth.max(node_outcome.subtree_depth);
    res
}

fn parse_tsconfig_inner(
    guard: &crate::read::GuardCtx<'_>,
    rel: &str,
    depth: usize,
    visited: &mut FxHashSet<String>,
    memo: &mut TsConfigMemo,
    visits_left: &mut usize,
    outcome: &mut ParseOutcome,
) -> Option<TsConfig> {
    let guarded = guard.read(rel).ok()?;
    if guarded.bytes > MAX_TSCONFIG_BYTES {
        return None;
    }
    let cleaned = strip_jsonc(&guarded.text);
    let val: serde_json::Value = serde_json::from_str(&cleaned).ok()?;
    let obj = val.as_object()?;
    let cfg_dir = dir_of(rel);

    let mut cfg = TsConfig::default();
    if let Some(ext) = obj.get("extends") {
        let parents: Vec<&str> = match ext {
            serde_json::Value::String(s) => vec![s.as_str()],
            serde_json::Value::Array(arr) => arr.iter().filter_map(|v| v.as_str()).collect(),
            _ => {
                cfg.incomplete = true;
                Vec::new()
            }
        };
        for p in parents {
            // Charge budget before resolving/reading any parent so huge extends lists stop immediately.
            if !consume_visit(visits_left, outcome) {
                cfg.incomplete = true;
                break;
            }
            let mut child_outcome = ParseOutcome::default();
            if let Some(parent_rel) = resolve_extends_path(guard, cfg_dir, p) {
                if let Some(parent_cfg) = parse_tsconfig_visited(
                    guard,
                    &parent_rel,
                    depth + 1,
                    visited,
                    memo,
                    visits_left,
                    &mut child_outcome,
                ) {
                    if parent_cfg.base_url.is_some() {
                        cfg.base_url = parent_cfg.base_url;
                    }
                    if !parent_cfg.paths.is_empty() {
                        cfg.paths = parent_cfg.paths;
                    }
                    if parent_cfg.incomplete {
                        cfg.incomplete = true;
                    }
                } else {
                    cfg.incomplete = true;
                }
                outcome.hit_cycle |= child_outcome.hit_cycle;
                outcome.hit_depth |= child_outcome.hit_depth;
                outcome.hit_budget |= child_outcome.hit_budget;
                outcome.subtree_depth = outcome.subtree_depth.max(child_outcome.subtree_depth + 1);
            } else {
                cfg.incomplete = true;
            }
        }
    }

    if let Some(opts) = obj.get("compilerOptions").and_then(|v| v.as_object()) {
        let mut local_base = None;
        if let Some(b) = opts.get("baseUrl").and_then(|v| v.as_str()) {
            if let Some(norm) = normalize_repo_path(cfg_dir, b) {
                local_base = Some(norm.clone());
                cfg.base_url = Some(norm);
            } else {
                cfg.incomplete = true;
            }
        }
        if let Some(paths_obj) = opts.get("paths").and_then(|v| v.as_object()) {
            let paths_base = local_base
                .or_else(|| cfg.base_url.clone())
                .unwrap_or_else(|| cfg_dir.to_string());
            let mut rules = Vec::new();
            for (pattern, targets_val) in paths_obj {
                let Some(arr) = targets_val.as_array() else {
                    cfg.incomplete = true;
                    continue;
                };
                let targets: Vec<String> = arr
                    .iter()
                    .filter_map(|v| v.as_str())
                    .map(|s| s.trim().replace('\\', "/"))
                    .filter(|s| !s.is_empty())
                    .collect();
                if targets.is_empty() {
                    continue;
                }
                let pat = pattern.trim().replace('\\', "/");
                if let Some((pre, suf)) = pat.split_once('*') {
                    // Only single-wildcard TS patterns are valid in tsconfig.json.
                    if suf.contains('*') {
                        cfg.incomplete = true;
                        continue;
                    }
                    rules.push(PathRule {
                        prefix: pre.to_string(),
                        suffix: suf.to_string(),
                        wildcard: true,
                        paths_base: paths_base.clone(),
                        targets,
                    });
                } else {
                    rules.push(PathRule {
                        prefix: pat,
                        suffix: String::new(),
                        wildcard: false,
                        paths_base: paths_base.clone(),
                        targets,
                    });
                }
            }
            rules.sort_by(|a, b| {
                a.wildcard
                    .cmp(&b.wildcard)
                    .then(b.prefix.len().cmp(&a.prefix.len()))
                    .then(b.suffix.len().cmp(&a.suffix.len()))
                    .then(a.prefix.cmp(&b.prefix))
                    .then(a.suffix.cmp(&b.suffix))
            });
            cfg.paths = rules;
        }
    }
    Some(cfg)
}

pub(super) fn match_js_stem(cand: String, js_stems: &FxHashSet<String>) -> Option<String> {
    let stripped = strip_js_ext(&cand).to_string();
    if js_stems.contains(&stripped) {
        return Some(stripped);
    }
    let idx = if stripped.is_empty() {
        "index".to_string()
    } else {
        format!("{stripped}/index")
    };
    js_stems.contains(&idx).then_some(idx)
}

fn tsconfig_for_file<'a>(configs: &'a TsConfigMap, from_file: &str) -> Option<&'a TsConfig> {
    if configs.by_dir.is_empty() {
        return None;
    }
    let mut cur: Option<&str> = Some(dir_of(from_file));
    loop {
        let d = cur?;
        if let Some(c) = configs.by_dir.get(d) {
            return Some(c);
        }
        cur = if d.is_empty() { None } else { Some(dir_of(d)) };
    }
}

fn match_path_rule<'a>(rule: &PathRule, module: &'a str) -> Option<&'a str> {
    if !rule.wildcard {
        (module == rule.prefix || strip_js_ext(module) == rule.prefix).then_some("")
    } else if module.len() >= rule.prefix.len() + rule.suffix.len()
        && module.starts_with(&rule.prefix)
        && module.ends_with(&rule.suffix)
    {
        Some(&module[rule.prefix.len()..module.len() - rule.suffix.len()])
    } else {
        None
    }
}

fn expand_path_target(rule: &PathRule, target: &str, matched: &str) -> Option<String> {
    if !rule.wildcard {
        return Some(target.to_string());
    }
    if let Some((t_pre, t_suf)) = target.split_once('*') {
        if t_suf.contains('*') {
            return None;
        }
        Some(format!("{t_pre}{matched}{t_suf}"))
    } else {
        Some(target.to_string())
    }
}

/// True when the tail segment of `spec` matches `target_file`'s stem (or parent dir for `index.*`).
pub(crate) fn spec_could_name_js_file(spec: &str, target_file: &str) -> bool {
    let spec_clean = spec.trim().replace('\\', "/");
    let spec_clean = spec_clean.trim_end_matches('/');
    let spec_tail = spec_clean.rsplit('/').next().unwrap_or("");
    let spec_stem = strip_js_ext(spec_tail);
    if spec_stem.is_empty() {
        return false;
    }
    let target_stem_path = strip_js_ext(target_file);
    let target_tail = target_stem_path.rsplit('/').next().unwrap_or("");
    if spec_stem == target_tail {
        return true;
    }
    if target_tail == "index"
        && let Some(parent_dir) = target_stem_path.rsplit_once('/').map(|(d, _)| d)
        && let Some(parent_name) = parent_dir.rsplit('/').next()
    {
        return spec_stem == parent_name;
    }
    false
}

fn looks_like_unconfigured_alias(spec: &str) -> bool {
    spec.starts_with("@/") || spec.starts_with("~/")
}

/// Resolve a relative or `tsconfig`/`jsconfig` alias/baseUrl JS/TS specifier against `is_file`.
/// When `target_hint` is set, fails closed (`JsAliasResolution::Ambiguous`) if an alias or incomplete
/// config could plausibly name `target_hint` without resolving unambiguously.
pub(crate) fn resolve_js_import(
    configs: &TsConfigMap,
    importer: &str,
    spec: &str,
    target_hint: Option<&str>,
    is_file: impl Fn(&str) -> bool,
) -> JsAliasResolution {
    let spec_norm = spec.trim().replace('\\', "/");
    if spec_norm.is_empty() {
        return JsAliasResolution::None;
    }
    if spec_norm.starts_with('.') {
        let Some(base) = normalize_repo_path(dir_of(importer), &spec_norm) else {
            return JsAliasResolution::None;
        };
        let wrote_ext = strip_js_ext(&base).len() != base.len();
        let Some((file, via_index)) = resolve_js_candidate_file(&base, wrote_ext, &is_file) else {
            return JsAliasResolution::None;
        };
        return JsAliasResolution::Resolved(JsResolvedImport {
            file,
            wrote_ext,
            via_index,
            kind: JsImportKind::Relative,
        });
    }

    let Some(cfg) = tsconfig_for_file(configs, importer) else {
        if looks_like_unconfigured_alias(&spec_norm)
            && target_hint.is_some_and(|t| spec_could_name_js_file(&spec_norm, t))
        {
            return JsAliasResolution::Ambiguous(format!(
                "path alias `{spec}` may reference `{}` but no tsconfig.json or jsconfig.json covers `{importer}`",
                target_hint.unwrap_or("")
            ));
        }
        return JsAliasResolution::None;
    };

    let spec_wrote_ext = strip_js_ext(&spec_norm).len() != spec_norm.len();
    let mut matched_any_rule = false;
    for (rule_idx, rule) in cfg.paths.iter().enumerate() {
        let Some(matched) = match_path_rule(rule, &spec_norm) else {
            continue;
        };
        matched_any_rule = true;
        let mut hits: Vec<JsResolvedImport> = Vec::new();
        let mut had_invalid_target = false;
        for (target_idx, target) in rule.targets.iter().enumerate() {
            let Some(expanded) = expand_path_target(rule, target, matched) else {
                had_invalid_target = true;
                continue;
            };
            let Some(norm) = normalize_repo_path(&rule.paths_base, &expanded) else {
                continue;
            };
            let cand_wrote_ext = spec_wrote_ext || strip_js_ext(&norm).len() != norm.len();
            if let Some((file, via_index)) =
                resolve_js_candidate_file(&norm, cand_wrote_ext, &is_file)
                && !hits.iter().any(|h| h.file == file)
            {
                hits.push(JsResolvedImport {
                    file,
                    wrote_ext: spec_wrote_ext,
                    via_index,
                    kind: JsImportKind::PathsRule {
                        rule_idx,
                        target_idx,
                    },
                });
            }
        }
        if hits.len() > 1 {
            if target_hint.is_none_or(|t| hits.iter().any(|h| h.file == t)) {
                let paths: Vec<&str> = hits.iter().map(|h| h.file.as_str()).collect();
                return JsAliasResolution::Ambiguous(format!(
                    "path alias `{spec}` in `{importer}` matches multiple targets ({})",
                    paths.join(", ")
                ));
            }
            return JsAliasResolution::None;
        }
        if let Some(hit) = hits.into_iter().next() {
            if had_invalid_target && target_hint.is_none_or(|t| hit.file == t) {
                return JsAliasResolution::Ambiguous(format!(
                    "path alias `{spec}` in `{importer}` matched a rule with unsupported wildcard targets"
                ));
            }
            return JsAliasResolution::Resolved(hit);
        }
        if had_invalid_target && target_hint.is_some_and(|t| spec_could_name_js_file(&spec_norm, t))
        {
            return JsAliasResolution::Ambiguous(format!(
                "path alias `{spec}` in `{importer}` has unsupported wildcard targets and may reference `{}`",
                target_hint.unwrap_or("")
            ));
        }
    }

    if let Some(base) = &cfg.base_url
        && let Some(norm) = normalize_repo_path(base, &spec_norm)
        && let Some((file, via_index)) = resolve_js_candidate_file(&norm, spec_wrote_ext, &is_file)
    {
        return JsAliasResolution::Resolved(JsResolvedImport {
            file,
            wrote_ext: spec_wrote_ext,
            via_index,
            kind: JsImportKind::BaseUrl,
        });
    }

    if let Some(t) = target_hint
        && spec_could_name_js_file(&spec_norm, t)
    {
        if cfg.incomplete {
            return JsAliasResolution::Ambiguous(format!(
                "import `{spec}` in `{importer}` may reference `{t}`, but the governing tsconfig/jsconfig is incomplete or has an unresolved `extends`"
            ));
        }
        if !matched_any_rule && looks_like_unconfigured_alias(&spec_norm) {
            return JsAliasResolution::Ambiguous(format!(
                "path alias `{spec}` in `{importer}` may reference `{t}` but matches no rule in tsconfig/jsconfig"
            ));
        }
    }
    JsAliasResolution::None
}

/// Rewrite a non-relative `tsconfig`/`jsconfig` alias or `baseUrl` import specifier from `from_norm` to `to_norm`,
/// verifying that the rewritten specifier round-trips unambiguously to `to_norm` in the post-move workspace.
pub(crate) fn rewrite_js_alias_specifier(
    configs: &TsConfigMap,
    importer: &str,
    spec: &str,
    hit: &JsResolvedImport,
    from_norm: &str,
    to_norm: &str,
    post_move_is_file: impl Fn(&str) -> bool,
) -> std::result::Result<String, String> {
    let new_target_path = if hit.wrote_ext {
        let written = &spec[strip_js_ext(spec).len()..];
        if written == &from_norm[strip_js_ext(from_norm).len()..] {
            to_norm.to_string()
        } else {
            format!("{}{written}", strip_js_ext(to_norm))
        }
    } else {
        let stem = strip_js_ext(to_norm);
        if hit.via_index {
            if stem == "index" {
                String::new()
            } else if let Some(dir) = stem.strip_suffix("/index") {
                dir.to_string()
            } else {
                stem.to_string()
            }
        } else {
            stem.to_string()
        }
    };

    let cfg = tsconfig_for_file(configs, importer).ok_or_else(|| {
        format!("no tsconfig.json or jsconfig.json covers `{importer}` for alias `{spec}`")
    })?;

    let candidate = match hit.kind {
        JsImportKind::PathsRule {
            rule_idx,
            target_idx,
        } => {
            let rule = cfg
                .paths
                .get(rule_idx)
                .ok_or_else(|| format!("missing path rule for alias `{spec}`"))?;
            if !rule.wildcard {
                return Err(format!(
                    "exact path alias `{spec}` in tsconfig/jsconfig cannot be rewritten when moving `{from_norm}` to `{to_norm}`"
                ));
            }
            let target = rule
                .targets
                .get(target_idx)
                .ok_or_else(|| format!("missing path target for alias `{spec}`"))?;
            let (t_pre, t_suf) = target.split_once('*').ok_or_else(|| {
                format!("path alias `{spec}` target `{target}` has no wildcard and cannot be rewritten for `{to_norm}`")
            })?;
            if t_suf.contains('*') {
                return Err(format!(
                    "path alias `{spec}` target `{target}` has multiple wildcards"
                ));
            }
            let norm_pre = normalize_repo_path(&rule.paths_base, t_pre).ok_or_else(|| {
                format!("path alias `{spec}` target prefix `{t_pre}` escapes repository root")
            })?;
            let full_pre = if (t_pre.is_empty() || t_pre.ends_with('/')) && !norm_pre.is_empty() {
                format!("{norm_pre}/")
            } else {
                norm_pre
            };
            let rest = new_target_path.strip_prefix(&full_pre).ok_or_else(|| {
                format!(
                    "moved target `{to_norm}` falls outside path alias `{spec}` prefix `{full_pre}`"
                )
            })?;
            let captured = rest.strip_suffix(t_suf).ok_or_else(|| {
                format!(
                    "moved target `{to_norm}` does not match path alias `{spec}` suffix `{t_suf}`"
                )
            })?;
            format!("{}{}{}", rule.prefix, captured, rule.suffix)
        }
        JsImportKind::BaseUrl => {
            let base = cfg
                .base_url
                .as_deref()
                .ok_or_else(|| format!("missing baseUrl for import `{spec}` in `{importer}`"))?;
            if base.is_empty() {
                new_target_path
            } else {
                let prefix = format!("{base}/");
                new_target_path
                    .strip_prefix(&prefix)
                    .ok_or_else(|| {
                        format!(
                            "moved target `{to_norm}` falls outside baseUrl `{base}` for import `{spec}`"
                        )
                    })?
                    .to_string()
            }
        }
        JsImportKind::Relative => {
            return Err(format!("relative import `{spec}` is not a path alias"));
        }
    };

    if candidate.is_empty() || candidate.starts_with('.') {
        return Err(format!(
            "rewritten alias `{candidate}` for `{spec}` -> `{to_norm}` is not a valid path alias"
        ));
    }

    match resolve_js_import(
        configs,
        importer,
        &candidate,
        Some(to_norm),
        post_move_is_file,
    ) {
        JsAliasResolution::Resolved(rt) if rt.file == to_norm => Ok(candidate),
        JsAliasResolution::Resolved(rt) => Err(format!(
            "rewritten alias `{candidate}` resolves to `{}` instead of `{to_norm}`",
            rt.file
        )),
        JsAliasResolution::Ambiguous(msg) => Err(msg),
        JsAliasResolution::None => Err(format!(
            "rewritten alias `{candidate}` does not resolve back to `{to_norm}`"
        )),
    }
}

pub(super) fn resolve_js_alias(
    configs: &TsConfigMap,
    from_file: &str,
    module: &str,
    js_stems: &FxHashSet<String>,
) -> Option<String> {
    if module.is_empty() || module.starts_with('.') || configs.by_dir.is_empty() {
        return None;
    }
    let module = module.trim().replace('\\', "/");
    let cfg = tsconfig_for_file(configs, from_file)?;

    for rule in &cfg.paths {
        let Some(matched) = match_path_rule(rule, &module) else {
            continue;
        };
        for target in &rule.targets {
            let Some(expanded) = expand_path_target(rule, target, matched) else {
                continue;
            };
            if let Some(norm) = normalize_repo_path(&rule.paths_base, &expanded)
                && let Some(hit) = match_js_stem(norm, js_stems)
            {
                return Some(hit);
            }
        }
    }

    if let Some(base) = &cfg.base_url
        && let Some(norm) = normalize_repo_path(base, &module)
        && let Some(hit) = match_js_stem(norm, js_stems)
    {
        return Some(hit);
    }
    None
}

pub(super) fn first(m: &str) -> &str {
    m.split(['/', '.', ':'])
        .find(|s| !s.is_empty())
        .unwrap_or("")
}

/// The qualifier of a call (the object in `obj.f()`, the path in `a::f()`, as its last plain name) and whether the call is on
/// a value (`.`) rather than through a path.
pub(super) fn qualifier(call: &Node, name: &Node, src: &[u8]) -> (String, bool) {
    // Java keeps the receiver of `obj.method()` in the `object` field.
    if let Some(o) = call.child_by_field_name("object") {
        return (o.utf8_text(src).map_or(String::new(), last_word), true);
    }
    let Some(f) = call
        .child_by_field_name("function")
        .or_else(|| call.named_child(0))
    else {
        return (String::new(), false);
    };
    let text = f.utf8_text(src).unwrap_or("");
    let name = name.utf8_text(src).unwrap_or("");
    let Some(rest) = text.strip_suffix(name).filter(|r| !r.is_empty()) else {
        return (String::new(), false);
    };
    let member = rest.ends_with('.') || rest.ends_with("?.") || rest.ends_with("->");
    // A computed receiver (`new Hono().get()`, `f()?.g()`, `a[0].f()`) has no name to resolve through.
    if member && rest.contains([')', ']']) {
        return (String::new(), true);
    }
    (
        last_word(rest.trim_end_matches(['.', ':', '?', '!', '-', '>'])),
        member,
    )
}
pub(super) fn last_word(s: &str) -> String {
    s.rsplit(['.', ':', '(', ')', ' '])
        .find(|w| !w.is_empty())
        .unwrap_or("")
        .to_string()
}

/// The `export ... from 'module'` statement `n` is, if it hands names on: `{ a, b as c }` by name, `*` as a star. `export * as
/// ns from` binds a namespace, which no call here resolves through, so it is left out.
pub(super) fn reexport_of(n: Node, src: &[u8]) -> Option<ReExport> {
    let unquote = |x: Node| {
        x.utf8_text(src)
            .ok()
            .map(|t| t.trim_matches(['"', '\'']).to_string())
    };
    let mut cur = n.walk();
    let children: Vec<Node> = n.children(&mut cur).collect();
    // On tree-sitter `ERROR` nodes (e.g. `export ... from "..." with/assert { ... }`),
    // `child_by_field_name("source")` can return `None` even when `field_name_for_child` reports `"source"`.
    let source = n.child_by_field_name("source").or_else(|| {
        children.iter().enumerate().find_map(|(i, &c)| {
            let idx = u32::try_from(i).ok()?;
            (n.field_name_for_child(idx) == Some("source")).then_some(c)
        })
    })?;
    let module = unquote(source)?;
    if children.iter().any(|c| c.kind() == "namespace_export") {
        return None;
    }
    let Some(clause) = children.iter().find(|c| c.kind() == "export_clause") else {
        return Some(ReExport {
            module,
            names: None,
        });
    };
    let mut cur = clause.walk();
    let names = clause
        .named_children(&mut cur)
        .filter(|s| s.kind() == "export_specifier")
        .filter_map(|s| {
            let original = unquote(s.child_by_field_name("name")?)?;
            let exported = s
                .child_by_field_name("alias")
                .and_then(unquote)
                .unwrap_or_else(|| original.clone());
            Some((exported, original))
        })
        .collect();
    Some(ReExport {
        module,
        names: Some(names),
    })
}

/// The names a Python `import a.b`, `import a as p`, `from m import x as y` or `from m import *` statement binds (#411).
pub(super) fn python_imports(n: Node, src: &[u8]) -> Vec<PyImport> {
    let text = |x: Node| {
        x.utf8_text(src)
            .unwrap_or("")
            .split_whitespace()
            .collect::<String>()
    };
    let mut module_level = true;
    let mut p = n.parent();
    while let Some(x) = p {
        if matches!(
            x.kind(),
            "function_definition" | "class_definition" | "lambda"
        ) {
            module_level = false;
            break;
        }
        p = x.parent();
    }
    let item = |x: Node| -> Option<(String, String)> {
        // (name in the module, name bound here)
        match x.kind() {
            "dotted_name" => Some((text(x), text(x))),
            "aliased_import" => Some((
                text(x.child_by_field_name("name")?),
                text(x.child_by_field_name("alias")?),
            )),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut cur = n.walk();
    match n.kind() {
        "import_statement" => {
            for x in n.children_by_field_name("name", &mut cur) {
                let Some((module, bound)) = item(x) else {
                    continue;
                };
                // `import a.b` binds `a`; `import a.b as p` binds `p` to `a.b`.
                let (bound, module) = if x.kind() == "dotted_name" {
                    let head = module.split('.').next().unwrap_or("").to_string();
                    // The dotted path itself is tracked too: `urllib.request.urlopen()` goes through `urllib.request`.
                    if head != module {
                        out.push(PyImport {
                            bound: module.clone(),
                            module: module.clone(),
                            name: None,
                            star: false,
                            module_level,
                        });
                    }
                    (head.clone(), head)
                } else {
                    (bound, module)
                };
                out.push(PyImport {
                    bound,
                    module,
                    name: None,
                    star: false,
                    module_level,
                });
            }
        }
        "import_from_statement" => {
            let Some(module) = n.child_by_field_name("module_name").map(text) else {
                return out;
            };
            let mut c = n.walk();
            if n.children(&mut c).any(|k| k.kind() == "wildcard_import") {
                out.push(PyImport {
                    bound: String::new(),
                    module: module.clone(),
                    name: None,
                    star: true,
                    module_level,
                });
            }
            for x in n.children_by_field_name("name", &mut cur) {
                if let Some((name, bound)) = item(x) {
                    out.push(PyImport {
                        bound,
                        module: module.clone(),
                        name: Some(name),
                        star: false,
                        module_level,
                    });
                }
            }
        }
        _ => {}
    }
    out
}

/// A Python file's `__all__`: absent, a list of names we can read, or built some other way (then nothing is known).
#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) enum PyAll {
    #[default]
    Absent,
    Unknown,
    Names(FxHashSet<String>),
}

pub(super) fn python_all(root: Node, src: &[u8]) -> PyAll {
    let text = |x: Node| x.utf8_text(src).unwrap_or("");
    let mut out = PyAll::Absent;
    let mut cur = root.walk();
    for s in root.named_children(&mut cur) {
        if s.kind() != "expression_statement" {
            continue;
        }
        let Some(a) = s.named_child(0) else { continue };
        match a.kind() {
            "assignment" | "augmented_assignment" => {
                if a.child_by_field_name("left").map(text) != Some("__all__") {
                    continue;
                }
                let names: Option<Vec<String>> = a
                    .child_by_field_name("right")
                    .filter(|r| matches!(r.kind(), "list" | "tuple"))
                    .and_then(|r| {
                        let mut c = r.walk();
                        r.named_children(&mut c)
                            .map(|e| {
                                (e.kind() == "string")
                                    .then(|| text(e).trim_matches(['"', '\'']).to_string())
                            })
                            .collect()
                    });
                out = match (names, out) {
                    (Some(n), PyAll::Absent) => PyAll::Names(n.into_iter().collect()),
                    (Some(n), PyAll::Names(mut set)) if a.kind() == "augmented_assignment" => {
                        set.extend(n);
                        PyAll::Names(set)
                    }
                    (Some(n), _) if a.kind() == "assignment" => {
                        PyAll::Names(n.into_iter().collect())
                    }
                    _ => PyAll::Unknown,
                };
            }
            // `__all__.extend(..)`, `__all__ += other.__all__` are built at run time.
            "call" if text(a).starts_with("__all__.") => out = PyAll::Unknown,
            _ => {}
        }
    }
    out
}

/// The plain name a Python call goes through (`flask` in `flask.Flask()`), unless the function around the call binds that
/// name itself (a parameter, an assignment, a loop variable), in which case it is a value and not an imported module.
pub(super) fn py_module_name(obj: Node, src: &[u8]) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    let mut cur = obj;
    while cur.kind() == "attribute" {
        let attr = cur.child_by_field_name("attribute")?.utf8_text(src).ok()?;
        parts.push(attr);
        cur = cur.child_by_field_name("object")?;
    }
    if cur.kind() != "identifier" {
        return None;
    }
    let name = cur.utf8_text(src).ok()?;
    if matches!(name, "self" | "cls") {
        return None;
    }
    let mut p = cur.parent();
    while let Some(x) = p {
        if matches!(x.kind(), "function_definition" | "lambda") {
            let text = x.utf8_text(src).ok()?;
            let in_params = x
                .child_by_field_name("parameters")
                .is_some_and(|ps| ps.utf8_text(src).is_ok_and(|t| has_word(t, name)));
            let rebound_non_import = text.lines().any(|line| {
                let t = line.trim_start();
                !t.starts_with("import ") && !t.starts_with("from ") && rebinds(line, name)
            });
            if in_params || rebound_non_import {
                return None;
            }
        }
        p = x.parent();
    }
    parts.push(name);
    parts.reverse();
    Some(parts.join("."))
}

/// Names an import statement binds, each with the module it comes from.
pub(super) fn bindings(l: Lang, text: &str) -> Vec<(String, String)> {
    let text = text.trim().trim_end_matches(';');
    match l {
        Lang::Rust => rust_use(text),
        Lang::Ts | Lang::Tsx | Lang::Js => {
            let stripped =
                (text.contains("//") || text.contains("/*")).then(|| strip_js_comments(text));
            let text = stripped.as_deref().unwrap_or(text);
            let clause = text
                .strip_prefix("import")
                .filter(|r| {
                    r.starts_with(|c: char| {
                        c.is_whitespace() || matches!(c, '{' | '*' | '"' | '\'')
                    })
                })
                .unwrap_or(text)
                .trim_start();
            // `import type X` / `import type {..}` drops `type`; `import typeFoo` binds `typeFoo`.
            let clause = match clause.strip_prefix("type") {
                Some(rest)
                    if rest.starts_with(|c: char| c.is_whitespace() || c == '{' || c == '*') =>
                {
                    rest.trim_start()
                }
                _ => clause,
            };
            if let Some(binding) = parse_ts_import_require(clause) {
                return vec![binding];
            }
            let Some((binding_clause, module)) = find_js_from_module(clause) else {
                return vec![];
            };
            let module = module.to_string();
            binding_clause
                .trim()
                .replace(['{', '}'], ",")
                .split(',')
                .filter_map(|p| {
                    let p = p.trim();
                    let p = p.strip_prefix("type ").map(str::trim).unwrap_or(p);
                    let bound = p
                        .rsplit(" as ")
                        .next()?
                        .trim()
                        .trim_start_matches("* ")
                        .trim();
                    (!bound.is_empty() && bound != "*").then(|| (bound.to_string(), module.clone()))
                })
                .collect()
        }
        Lang::Python => {
            // `# comments` inside a parenthesized, multi-line import are not names.
            let text: String = text
                .lines()
                .map(|l| l.split_once('#').map_or(l, |(code, _)| code))
                .collect::<Vec<_>>()
                .join(" ");
            let text = text.trim();
            if let Some(rest) = text.strip_prefix("from ") {
                let Some((module, names)) = rest.split_once(" import ") else {
                    return vec![];
                };
                names
                    .trim_matches(['(', ')', ' '])
                    .split(',')
                    .filter_map(|n| {
                        let n = n.trim();
                        let bound = n.rsplit(" as ").next()?.trim();
                        (!bound.is_empty() && bound != "*")
                            .then(|| (bound.to_string(), module.trim().to_string()))
                    })
                    .collect()
            } else {
                text.trim_start_matches("import ")
                    .split(',')
                    .filter_map(|n| {
                        let n = n.trim();
                        let (module, bound) =
                            n.split_once(" as ").map_or((n, first(n)), |(m, b)| (m, b));
                        (!module.is_empty())
                            .then(|| (bound.trim().to_string(), module.trim().to_string()))
                    })
                    .collect()
            }
        }
        Lang::Java => {
            let path = text
                .trim_start_matches("import")
                .trim()
                .trim_start_matches("static ")
                .trim();
            let bound = path.rsplit('.').next().unwrap_or(path);
            if bound == "*" {
                vec![]
            } else {
                vec![(bound.to_string(), path.to_string())]
            }
        }
        Lang::Go => {
            // An interpreted string (`"a/b"`) or a raw one (`` `a/b` ``), after an optional alias (`name`, `.` or `_`).
            let Some(q) = text.find(['"', '`']) else {
                return vec![];
            };
            let quote = text[q..].chars().next().unwrap_or('"');
            let module = text[q + 1..].trim_end_matches(quote).to_string();
            let alias = text[..q].trim();
            // A dot import puts the package's names in scope unqualified and a blank one binds nothing.
            if alias == "." || alias == "_" {
                return vec![];
            }
            let bound = if alias.is_empty() {
                // `gopkg/v2` is package `gopkg`: a major-version suffix is not the package name.
                let mut segs = module.rsplit('/');
                let last = segs.next().unwrap_or(&module);
                let is_version = last.len() > 1
                    && last.starts_with('v')
                    && last[1..].chars().all(|c| c.is_ascii_digit());
                if is_version {
                    segs.next().unwrap_or(last).to_string()
                } else {
                    last.to_string()
                }
            } else {
                alias.to_string()
            };
            vec![(bound, module)]
        }
        Lang::Cobol | Lang::Jcl | Lang::Hlasm => vec![],
        // `#include "a/b.h"`: bound by its path as written, so a lookup by function name never meets it.
        Lang::C | Lang::Cpp => {
            // `"./h.h"` and `"sub\h.h"` name the same files as `"h.h"` and `"sub/h.h"`.
            let path = c::include_path(text).replace('\\', "/");
            let path = path.trim_start_matches("./").to_string();
            if path.is_empty() {
                vec![]
            } else {
                vec![(path.clone(), path)]
            }
        }
    }
}

/// `a::b::{c, d as e, f::g}` -> (c, a::b), (e, a::b), (g, a::b::f); `a::b` -> (b, a).
pub(super) fn rust_use(text: &str) -> Vec<(String, String)> {
    let text: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out = Vec::new();
    rust_use_into(&text, "", &mut out);
    out
}

/// Split `s` on commas that sit outside any `{}` nesting.
fn split_top_commas(s: &str) -> Vec<&str> {
    let (mut depth, mut start, mut parts) = (0usize, 0, Vec::new());
    for (i, ch) in s.char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                parts.push(&s[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    parts.push(&s[start..]);
    parts
}

fn rust_use_into(text: &str, base: &str, out: &mut Vec<(String, String)>) {
    let text = text.trim();
    if text.is_empty() {
        return;
    }
    let join = |p: &str| {
        if base.is_empty() {
            p.to_string()
        } else {
            format!("{base}::{p}")
        }
    };
    // `{a::B, c::D}` with no path before the brace.
    if let Some(inner) = text.strip_prefix('{') {
        let inner = inner.strip_suffix('}').unwrap_or(inner);
        for item in split_top_commas(inner) {
            rust_use_into(item, base, out);
        }
        return;
    }
    if let Some((head, rest)) = text.split_once("::{") {
        let inner = rest.strip_suffix('}').unwrap_or(rest);
        let new_base = join(head.trim());
        for item in split_top_commas(inner) {
            let item = item.trim();
            if item == "self" {
                continue;
            }
            rust_use_into(item, &new_base, out);
        }
        return;
    }
    let text = join(text);
    let text = text.as_str();
    let (path, alias) = text
        .split_once(" as ")
        .map_or((text, None), |(p, a)| (p, Some(a.trim())));
    let Some((module, name)) = path.rsplit_once("::") else {
        return;
    };
    if name == "*" {
        return;
    }
    out.push((alias.unwrap_or(name).to_string(), module.to_string()));
}

/// The outside package a module belongs to, as its manager names it.
pub(super) fn package_of(l: Lang, module: &str) -> String {
    match l {
        Lang::Ts | Lang::Tsx | Lang::Js if module.starts_with('@') => {
            module.splitn(3, '/').take(2).collect::<Vec<_>>().join("/")
        }
        Lang::Go if module.contains('.') => {
            module.splitn(4, '/').take(3).collect::<Vec<_>>().join("/")
        }
        Lang::Java => module.splitn(3, '.').take(2).collect::<Vec<_>>().join("."),
        _ => first(module).replace('-', "_"),
    }
    .replace(' ', "_")
}

pub(super) const RUST_STD: &[&str] = &[
    "crate",
    "self",
    "super",
    "std",
    "core",
    "alloc",
    "proc_macro",
    "test",
];

pub(super) const PY_STDLIB: &str = "abc argparse array ast asyncio atexit base64 binascii bisect builtins bz2 calendar cmath cmd code codecs collections colorsys concurrent configparser contextlib contextvars copy csv ctypes curses dataclasses datetime dbm decimal difflib dis doctest email encodings enum errno faulthandler fcntl filecmp fileinput fnmatch fractions ftplib functools gc getopt getpass gettext glob graphlib grp gzip hashlib heapq hmac html http imaplib importlib inspect io ipaddress itertools json keyword linecache locale logging lzma mailbox marshal math mimetypes mmap msvcrt multiprocessing netrc numbers operator optparse os pathlib pdb pickle pkgutil platform plistlib poplib posixpath pprint profile pstats pty pwd queue random re readline reprlib resource runpy sched secrets select selectors shelve shlex shutil signal site smtplib socket socketserver sqlite3 ssl stat statistics string struct subprocess sys sysconfig syslog tarfile tempfile termios textwrap threading time timeit tkinter token tokenize tomllib trace traceback tracemalloc tty turtle types typing unicodedata unittest urllib uuid venv warnings wave weakref webbrowser winreg wsgiref xml xmlrpc zipapp zipfile zipimport zlib zoneinfo __future__";
pub(super) const NODE_BUILTINS: &str = "assert async_hooks buffer child_process cluster console constants crypto dgram diagnostics_channel dns domain events fs http http2 https inspector module net os path perf_hooks process punycode querystring readline repl stream string_decoder sys timers tls trace_events tty url util v8 vm wasi worker_threads zlib";

fn scan_js_quoted(s: &str) -> Option<(&str, usize)> {
    let quote = s.chars().next()?;
    if quote != '"' && quote != '\'' {
        return None;
    }
    let mut escaped = false;
    for (idx, ch) in s[1..].char_indices() {
        if escaped {
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == quote {
            return Some((&s[1..1 + idx], idx + 2));
        }
    }
    None
}

fn parse_ts_import_require(clause: &str) -> Option<(String, String)> {
    let (lhs, rhs) = clause.split_once('=')?;
    let name = lhs.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|c| c.is_alphanumeric() || c == '_' || c == '$')
    {
        return None;
    }
    let after_req = rhs.trim_start().strip_prefix("require")?.trim_start();
    let after_paren = after_req.strip_prefix('(')?.trim_start();
    let (module, end) = scan_js_quoted(after_paren)?;
    if after_paren[end..].trim() != ")" || module.is_empty() {
        return None;
    }
    Some((name.to_string(), module.to_string()))
}

fn strip_js_comments(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes.get(i..i + 2) == Some(b"//") || bytes.get(i..i + 2) == Some(b"/*") {
            i = super::source_imports::skip_js_ws_and_comments(bytes, i);
            out.push(' ');
            continue;
        }
        if matches!(bytes[i], b'"' | b'\'')
            && let Some((_, len)) = scan_js_quoted(&s[i..])
        {
            out.push_str(&s[i..i + len]);
            i += len;
            continue;
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn find_js_from_module(clause: &str) -> Option<(&str, &str)> {
    let mut brace_depth = 0usize;
    let mut skip_until = 0usize;
    for (i, ch) in clause.char_indices() {
        if i < skip_until {
            continue;
        }
        match ch {
            '"' | '\'' => {
                let (_, len) = scan_js_quoted(&clause[i..])?;
                skip_until = i + len;
            }
            '{' => brace_depth += 1,
            '}' => brace_depth = brace_depth.saturating_sub(1),
            'f' if brace_depth == 0 && clause[i..].starts_with("from") => {
                let before_ok = clause[..i]
                    .chars()
                    .next_back()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
                let after_ok = clause[i + 4..]
                    .chars()
                    .next()
                    .is_none_or(|c| !(c.is_alphanumeric() || c == '_' || c == '$'));
                if before_ok && after_ok {
                    let after_from = clause[i + 4..].trim_start();
                    if let Some((module, _)) = scan_js_quoted(after_from) {
                        return Some((&clause[..i], module));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(bound: &str, module: &str) -> (String, String) {
        (bound.to_string(), module.to_string())
    }

    #[test]
    fn bindings_handles_import_attributes_and_ts_require() {
        assert_eq!(
            bindings(
                Lang::Js,
                r#"import cfg from "./config.json" with { type: "json" };"#
            ),
            vec![pair("cfg", "./config.json")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                "import cfg from './config.json' assert { type: 'json' };"
            ),
            vec![pair("cfg", "./config.json")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                "import {\n  a,\n  b as c,\n} from \"./data.json\" with {\n  type: \"json\",\n  note: \"x}\\\"y\"\n};"
            ),
            vec![pair("a", "./data.json"), pair("c", "./data.json")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                r#"import { "from" as f } from "./m.json" with { type: "json" };"#
            ),
            vec![pair("f", "./m.json")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                r#"import type { Config } from "./config.json" with { type: "json" };"#
            ),
            vec![pair("Config", "./config.json")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                r#"import cfg from "./a\"b.json" with { type: "json" };"#
            ),
            vec![pair("cfg", r#"./a\"b.json"#)]
        );
        assert_eq!(
            bindings(
                Lang::Js,
                r#"import "./side-effect.json" with { type: "json" };"#
            ),
            vec![]
        );
        assert_eq!(
            bindings(Lang::Ts, r#"import fs = require("./x")"#),
            vec![pair("fs", "./x")]
        );
        assert_eq!(
            bindings(Lang::Ts, "import fs = require( './x' );"),
            vec![pair("fs", "./x")]
        );
        assert_eq!(
            bindings(Lang::Ts, r#"import typeFoo = require("./x");"#),
            vec![pair("typeFoo", "./x")]
        );
        assert_eq!(
            bindings(Lang::Ts, r#"import { a } from "./x=require('y')";"#),
            vec![pair("a", "./x=require('y')")]
        );
    }

    #[test]
    fn bindings_handles_from_ident_and_unicode() {
        assert_eq!(
            bindings(Lang::Js, r#"import from from "./m""#),
            vec![pair("from", "./m")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                "import café from \"./café.json\" with { type: \"json\" }"
            ),
            vec![pair("café", "./café.json")]
        );
    }

    #[test]
    fn bindings_handles_comments_in_js_ts_imports() {
        assert_eq!(
            bindings(Lang::Js, r#"import { foo } from /* explanation */ "./m""#),
            vec![pair("foo", "./m")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                r#"import { foo } from /* comment with "fake" */ "./m""#
            ),
            vec![pair("foo", "./m")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                "import /* leading */ {\n  // { from \"fake\"\n  a, // \"quoted\", fake\n  /* } from \"other\" */\n  b as c\n} from // note\n \"./m\" with { type: \"json\" };"
            ),
            vec![pair("a", "./m"), pair("c", "./m")]
        );
        assert_eq!(
            bindings(
                Lang::Ts,
                r#"import /* c */ type /* c */ fs /* c */ = /* c */ require( /* c */ "./x" /* c */ );"#
            ),
            vec![pair("fs", "./x")]
        );
        assert_eq!(
            bindings(Lang::Js, r#"import { a } from "http://example.com/m""#),
            vec![pair("a", "http://example.com/m")]
        );
        assert_eq!(
            bindings(Lang::Js, r#"import{a}from/*c*/"./m""#),
            vec![pair("a", "./m")]
        );
        assert_eq!(
            bindings(Lang::Js, r#"import fromFoo from "./m""#),
            vec![pair("fromFoo", "./m")]
        );
    }

    #[test]
    fn load_tsconfigs_diamond_extends_is_complete() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("base.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        )
        .unwrap();
        std::fs::write(root.join("a.json"), r#"{"extends":"./base.json"}"#).unwrap();
        std::fs::write(root.join("b.json"), r#"{"extends":"./base.json"}"#).unwrap();
        std::fs::write(
            root.join("tsconfig.json"),
            r#"{"extends":["./a.json","./b.json"]}"#,
        )
        .unwrap();

        let guard = crate::read::GuardCtx::new(root);
        let map = load_tsconfigs_with_guard(&guard, &["tsconfig.json".to_string()]);
        let cfg = &map.by_dir[""];
        assert!(!cfg.incomplete, "diamond extends must not set incomplete");
        assert_eq!(cfg.base_url.as_deref(), Some(""));
        assert_eq!(cfg.paths.len(), 1);

        // True cycles must still mark incomplete.
        std::fs::write(root.join("cycle-a.json"), r#"{"extends":"./cycle-b.json"}"#).unwrap();
        std::fs::write(root.join("cycle-b.json"), r#"{"extends":"./cycle-a.json"}"#).unwrap();
        std::fs::create_dir_all(root.join("cyclic")).unwrap();
        std::fs::write(
            root.join("cyclic/tsconfig.json"),
            r#"{"extends":"../cycle-a.json"}"#,
        )
        .unwrap();
        let map2 = load_tsconfigs_with_guard(&guard, &["cyclic/tsconfig.json".to_string()]);
        assert!(map2.by_dir["cyclic"].incomplete);
    }

    #[test]
    fn parse_tsconfig_memo_respects_remaining_depth() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(
            root.join("p2.json"),
            r#"{"compilerOptions":{"baseUrl":".","paths":{"@/*":["src/*"]}}}"#,
        )
        .unwrap();
        std::fs::write(root.join("p1.json"), r#"{"extends":"./p2.json"}"#).unwrap();
        std::fs::write(root.join("mid.json"), r#"{"extends":"./p1.json"}"#).unwrap();
        let guard = crate::read::GuardCtx::new(root);

        // Shallow parse populates `complete` with `subtree_depth == 2`.
        let mut memo = TsConfigMemo::default();
        let mut visited = FxHashSet::default();
        let shallow = parse_tsconfig_file(&guard, "mid.json", 0, &mut visited, &mut memo).unwrap();
        assert!(!shallow.incomplete);
        assert_eq!(shallow.base_url.as_deref(), Some(""));
        assert_eq!(shallow.paths.len(), 1);

        // Deep parse (`remaining == 2 == subtree_depth`) must not reuse the untruncated cache entry.
        let deep = parse_tsconfig_file(
            &guard,
            "mid.json",
            MAX_TSCONFIG_EXTENDS_DEPTH - 2,
            &mut visited,
            &mut memo,
        )
        .unwrap();
        assert!(deep.incomplete, "depth-limited lookup must mark incomplete");

        // Reverse order: deep first must not poison a subsequent shallow parse.
        let mut memo2 = TsConfigMemo::default();
        let deep_first = parse_tsconfig_file(
            &guard,
            "mid.json",
            MAX_TSCONFIG_EXTENDS_DEPTH - 2,
            &mut visited,
            &mut memo2,
        )
        .unwrap();
        assert!(deep_first.incomplete);
        let shallow_after =
            parse_tsconfig_file(&guard, "mid.json", 0, &mut visited, &mut memo2).unwrap();
        assert!(!shallow_after.incomplete);
        assert_eq!(shallow_after.base_url.as_deref(), Some(""));
        assert_eq!(shallow_after.paths.len(), 1);
    }

    #[test]
    fn parse_tsconfig_bounds_cyclic_and_depth_limited_dags() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let width = 4;
        let levels = MAX_TSCONFIG_EXTENDS_DEPTH;
        // Build a width-4 layered DAG of depth `MAX_TSCONFIG_EXTENDS_DEPTH` ending at a leaf (4^8 paths).
        std::fs::write(root.join("leaf.json"), r#"{"compilerOptions":{}}"#).unwrap();
        for level in (0..levels).rev() {
            let parents: Vec<String> = if level == levels - 1 {
                vec!["\"./leaf.json\"".to_string()]
            } else {
                (0..width)
                    .map(|i| format!("\"./l{}_{}.json\"", level + 1, i))
                    .collect()
            };
            let body = format!(r#"{{"extends":[{}]}}"#, parents.join(","));
            if level == 0 {
                std::fs::write(root.join("depth_root.json"), &body).unwrap();
            } else {
                for i in 0..width {
                    std::fs::write(root.join(format!("l{level}_{i}.json")), &body).unwrap();
                }
            }
        }
        let guard = crate::read::GuardCtx::new(root);
        let mut memo = TsConfigMemo::default();
        let mut visited = FxHashSet::default();
        let mut visits_left = MAX_TSCONFIG_EXTENDS_VISITS;
        let mut outcome = ParseOutcome::default();
        let cfg = parse_tsconfig_cached(
            &guard,
            "depth_root.json",
            0,
            &mut visited,
            &mut memo,
            &mut visits_left,
            &mut outcome,
        )
        .unwrap();
        assert!(cfg.incomplete);
        assert!(outcome.hit_depth);
        assert!(!memo.depth_limited.is_empty());
        assert!(MAX_TSCONFIG_EXTENDS_VISITS - visits_left <= MAX_TSCONFIG_EXTENDS_VISITS);

        // Build a width-4 layered DAG ending in a cycle (exponential without traversal budget).
        // Depth 5 -> cyc_a (5) -> cyc_b (6) -> cyc_a (7 < MAX_TSCONFIG_EXTENDS_DEPTH) hits the cycle check first.
        std::fs::write(root.join("cyc_a.json"), r#"{"extends":"./cyc_b.json"}"#).unwrap();
        std::fs::write(root.join("cyc_b.json"), r#"{"extends":"./cyc_a.json"}"#).unwrap();
        for level in (0..5).rev() {
            let parents: Vec<String> = if level == 4 {
                vec!["\"./cyc_a.json\"".to_string()]
            } else {
                (0..width)
                    .map(|i| format!("\"./c{}_{}.json\"", level + 1, i))
                    .collect()
            };
            let body = format!(r#"{{"extends":[{}]}}"#, parents.join(","));
            if level == 0 {
                std::fs::write(root.join("cyc_root.json"), &body).unwrap();
            } else {
                for i in 0..width {
                    std::fs::write(root.join(format!("c{level}_{i}.json")), &body).unwrap();
                }
            }
        }
        let mut memo2 = TsConfigMemo::default();
        let mut visits_left2 = MAX_TSCONFIG_EXTENDS_VISITS;
        let mut outcome2 = ParseOutcome::default();
        let cyc_cfg = parse_tsconfig_cached(
            &guard,
            "cyc_root.json",
            0,
            &mut visited,
            &mut memo2,
            &mut visits_left2,
            &mut outcome2,
        )
        .unwrap();
        assert!(cyc_cfg.incomplete);
        assert!(outcome2.hit_cycle);
        assert!(outcome2.hit_budget);
        assert_eq!(visits_left2, 0);
    }

    #[test]
    fn parse_tsconfig_self_references_stop_at_budget_without_rereading() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let count = 10_000;
        let guard = crate::read::GuardCtx::new(root);

        for spec in ["./tsconfig.json", "./tsconfig"] {
            let entries = vec![format!("\"{spec}\""); count];
            let body = format!(r#"{{"extends":[{}]}}"#, entries.join(","));
            assert!(body.len() < MAX_TSCONFIG_BYTES);
            std::fs::write(root.join("tsconfig.json"), &body).unwrap();

            crate::read::guard::GUARDED_READS.with_borrow_mut(Vec::clear);
            let mut memo = TsConfigMemo::default();
            let mut visited = FxHashSet::default();
            let mut visits_left = MAX_TSCONFIG_EXTENDS_VISITS;
            let mut outcome = ParseOutcome::default();
            let cfg = parse_tsconfig_cached(
                &guard,
                "tsconfig.json",
                0,
                &mut visited,
                &mut memo,
                &mut visits_left,
                &mut outcome,
            )
            .unwrap();
            let reads = crate::read::guard::GUARDED_READS.with_borrow(Clone::clone);

            assert!(cfg.incomplete, "spec={spec}");
            assert!(outcome.hit_cycle, "spec={spec}");
            assert!(outcome.hit_budget, "spec={spec}");
            assert_eq!(visits_left, 0, "spec={spec}");
            assert_eq!(reads, vec!["tsconfig.json".to_string()], "spec={spec}");
        }
    }
}
