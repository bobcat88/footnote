//! High-stakes edit classification for `code-impact --diff` (#331).
//!
//! Flags hard-to-undo changes (schema migrations, cross-crate public APIs, wire/disk formats,
//! encryption, secret handling, and data deletion) with a `"needs plan review"` notice, and
//! supports per-project tuning via `<root>/.footnote-impact.json` loaded through
//! `crate::read::safe_read_source`.

use crate::DiffFile;
use crate::read::safe_read_source;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// Notice attached to every high-stakes finding emitted by `impact_from_diff`.
pub(crate) const HIGH_STAKES_NOTICE: &str = "needs plan review";
/// Hard cap on the number of high-stakes entries emitted in one response.
pub(crate) const MAX_HIGH_STAKES_ENTRIES: usize = 20;
/// Maximum number of paths or symbols listed per high-stakes entry.
pub(crate) const MAX_EVIDENCE_PER_ENTRY: usize = 10;
/// Maximum number of custom rules honored from `.footnote-impact.json`.
const MAX_CONFIG_RULES: usize = 64;
/// Maximum number of patterns honored per config list.
const MAX_CONFIG_PATTERNS: usize = 128;

const CAT_STORAGE_SCHEMA: &str = "storage_schema";
const CAT_CROSS_CRATE_API: &str = "cross_crate_public_api";
const CAT_WIRE_OR_DISK_FORMAT: &str = "wire_or_disk_format";
const CAT_ENCRYPTION: &str = "encryption";
const CAT_SECRET_HANDLING: &str = "secret_handling";
const CAT_DATA_DELETION: &str = "data_deletion";

const REASON_STORAGE_SCHEMA: &str =
    "database schema or migration change (hard to reverse once applied)";
const REASON_CROSS_CRATE_API: &str = "changed symbol is called from another crate or package";
const REASON_WIRE_OR_DISK_FORMAT: &str =
    "wire protocol, manifest, or on-disk format change (compatibility risk)";
const REASON_ENCRYPTION: &str =
    "encryption, cipher, or key-derivation change (risk of data loss or weak crypto)";
const REASON_SECRET_HANDLING: &str = "secret, credential, token, or signing-key handling change";
const REASON_DATA_DELETION: &str =
    "destructive deletion, purge, or uninstall path (risk of irreversible data loss)";
const REASON_CUSTOM_DEFAULT: &str = "matches project high-stakes rule";

const TEST_PATH_PATTERNS: &[&str] = &[
    "tests/**",
    "**/tests/**",
    "test/**",
    "**/test/**",
    "__tests__/**",
    "**/__tests__/**",
    "*_test.*",
    "*.test.*",
    "*.spec.*",
    "test_*.*",
];

struct DefaultRule {
    category: &'static str,
    reason: &'static str,
    paths: &'static [&'static str],
    symbols: &'static [&'static str],
    hunk_keywords: &'static [&'static str],
}

const DEFAULT_RULES: &[DefaultRule] = &[
    DefaultRule {
        category: CAT_STORAGE_SCHEMA,
        reason: REASON_STORAGE_SCHEMA,
        paths: &["*migration*", "*migrations*", "*schema*", "*.sql"],
        symbols: &["*migration*", "*migrate*", "*schema_version*", "*schema*"],
        hunk_keywords: &[
            "create table",
            "alter table",
            "drop table",
            "pragma user_version",
            "schema_version",
            "migrate",
        ],
    },
    DefaultRule {
        category: CAT_WIRE_OR_DISK_FORMAT,
        reason: REASON_WIRE_OR_DISK_FORMAT,
        paths: &[
            "*protocol*",
            "*wire*",
            "*manifest*",
            "*format*",
            "*job_file*",
        ],
        symbols: &[
            "*protocol*",
            "*wire*",
            "*manifest*",
            "*format*",
            "schema_version",
            "wire_version",
            "protocol_version",
            "*job_file*",
        ],
        hunk_keywords: &[],
    },
    DefaultRule {
        category: CAT_ENCRYPTION,
        reason: REASON_ENCRYPTION,
        paths: &[
            "crates/sqlcipher-rust/**",
            "*encrypt*",
            "*cipher*",
            "*sqlcipher*",
            "*crypto*",
            "*keystore*",
            "*keyring*",
        ],
        symbols: &["encrypt*", "decrypt*", "*cipher*", "*rekey*", "*kdf*"],
        hunk_keywords: &[],
    },
    DefaultRule {
        category: CAT_SECRET_HANDLING,
        reason: REASON_SECRET_HANDLING,
        paths: &[
            "*secret*",
            "*token*",
            "*credential*",
            "*password*",
            "*passwd*",
            "*oauth*",
            "*api_key*",
            "*apikey*",
            "*private_key*",
            "*signing*",
        ],
        symbols: &[
            "*secret*",
            "*token*",
            "*credential*",
            "*password*",
            "*passwd*",
            "*oauth*",
            "*api_key*",
            "*apikey*",
            "*private_key*",
            "*signing*",
        ],
        hunk_keywords: &[],
    },
    DefaultRule {
        category: CAT_DATA_DELETION,
        reason: REASON_DATA_DELETION,
        paths: &[
            "*delete*",
            "*purge*",
            "*wipe*",
            "*truncate*",
            "*drop_table*",
            "*remove_dir_all*",
            "*destroy*",
            "*shred*",
            "*uninstall*",
        ],
        symbols: &[
            "*delete*",
            "*purge*",
            "*wipe*",
            "*truncate*",
            "*drop_table*",
            "*remove_dir_all*",
            "*destroy*",
            "*shred*",
            "*uninstall*",
        ],
        hunk_keywords: &[],
    },
];

/// Changed symbol descriptor passed into high-stakes classification.
pub(crate) struct ChangedSymbolInfo<'a> {
    pub name: &'a str,
    pub path: &'a str,
}

/// Inputs to [`classify_high_stakes`].
pub(crate) struct StakesInput<'a> {
    pub root: Option<&'a Path>,
    pub diff_files: &'a [DiffFile],
    pub untracked_files: &'a [String],
    pub changed_symbols: &'a [ChangedSymbolInfo<'a>],
    pub cross_crate_symbols: &'a [ChangedSymbolInfo<'a>],
}

/// One aggregated high-stakes category hit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HighStakesEntry {
    pub category: String,
    pub reason: String,
    pub paths: Vec<String>,
    pub symbols: Vec<String>,
}

impl HighStakesEntry {
    /// Serialize this entry with per-entry path and symbol caps enforced.
    pub(crate) fn to_bounded_json(&self) -> Value {
        let paths: Vec<&str> = self
            .paths
            .iter()
            .take(MAX_EVIDENCE_PER_ENTRY)
            .map(String::as_str)
            .collect();
        let symbols: Vec<&str> = self
            .symbols
            .iter()
            .take(MAX_EVIDENCE_PER_ENTRY)
            .map(String::as_str)
            .collect();
        json!({
            "category": self.category,
            "notice": HIGH_STAKES_NOTICE,
            "reason": self.reason,
            "paths": paths,
            "symbols": symbols,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct ImpactConfig {
    #[serde(default)]
    high_stakes: HighStakesConfig,
}

#[derive(Debug, Default, Deserialize)]
struct HighStakesConfig {
    #[serde(default)]
    add: Vec<CustomRuleConfig>,
    #[serde(default)]
    remove: RemoveConfig,
}

#[derive(Debug, Default, Deserialize)]
struct CustomRuleConfig {
    #[serde(default)]
    category: String,
    #[serde(default)]
    reason: String,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    symbols: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RemoveConfig {
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    paths: Vec<String>,
    #[serde(default)]
    symbols: Vec<String>,
}

#[derive(Default)]
struct FindingAcc {
    reason: String,
    paths: BTreeSet<String>,
    symbols: BTreeSet<String>,
}

fn default_reason_for(category: &str) -> Option<&'static str> {
    if category.eq_ignore_ascii_case(CAT_CROSS_CRATE_API) {
        return Some(REASON_CROSS_CRATE_API);
    }
    DEFAULT_RULES
        .iter()
        .find(|r| r.category.eq_ignore_ascii_case(category))
        .map(|r| r.reason)
}

fn canonical_default_category(category: &str) -> Option<&'static str> {
    if category.eq_ignore_ascii_case(CAT_CROSS_CRATE_API) {
        return Some(CAT_CROSS_CRATE_API);
    }
    DEFAULT_RULES
        .iter()
        .find(|r| r.category.eq_ignore_ascii_case(category))
        .map(|r| r.category)
}

fn load_config(root: Option<&Path>) -> HighStakesConfig {
    let Some(root) = root else {
        return HighStakesConfig::default();
    };
    let Ok(guarded) = safe_read_source(root, ".footnote-impact.json") else {
        return HighStakesConfig::default();
    };
    serde_json::from_str::<ImpactConfig>(&guarded.text)
        .map(|cfg| cfg.high_stakes)
        .unwrap_or_default()
}

fn normalize_path(path: &str) -> String {
    let replaced = path.replace('\\', "/");
    replaced.trim_start_matches("./").to_string()
}

/// Package or crate boundary used by `cross_crate_public_api`.
///
/// Workspace member containers (`crates/<name>`, `packages/<name>`, `apps/<name>`, `libs/<name>`,
/// `services/<name>`, `modules/<name>`) group by their two-segment member root; files under `src/`
/// or `lib/` belong to the root package; other paths fall back to the first two directory segments.
pub(crate) fn package_root(path: &str) -> String {
    let norm = normalize_path(path);
    let parts: Vec<&str> = norm.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() <= 1 {
        return ".".to_string();
    }
    let dirs = &parts[..parts.len() - 1];
    match dirs[0] {
        "crates" | "packages" | "apps" | "libs" | "services" | "modules" if dirs.len() >= 2 => {
            format!("{}/{}", dirs[0], dirs[1])
        }
        "src" | "lib" => dirs[0].to_string(),
        _ => dirs[..2.min(dirs.len())].join("/"),
    }
}

/// Case-insensitive flat glob matcher (`*` / `**` match any run of chars, `?` matches one char).
/// Iterative O(P + T) two-pointer scan with zero recursion.
pub(crate) fn glob_match_flat(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().map(|c| c.to_ascii_lowercase()).collect();
    let t: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t.len() {
        if pi < p.len() && p[pi] == '*' {
            while pi < p.len() && p[pi] == '*' {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// Case-insensitive path glob matcher supporting `*`, `?`, and `**`.
///
/// Patterns containing `/` match anchored path segments (`**` matches zero or more segments).
/// Patterns without `/` match any individual path segment (file name or folder name).
pub(crate) fn glob_match_path(pattern: &str, path: &str) -> bool {
    let norm_pat = normalize_path(pattern.trim());
    let norm_path = normalize_path(path.trim());
    if norm_pat.is_empty() || norm_path.is_empty() {
        return false;
    }
    let t_segs: Vec<&str> = norm_path.split('/').filter(|s| !s.is_empty()).collect();
    if t_segs.is_empty() {
        return false;
    }
    if !norm_pat.contains('/') {
        return t_segs.iter().any(|seg| glob_match_flat(&norm_pat, seg));
    }

    let p_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star_pi: Option<usize> = None;
    let mut star_ti = 0usize;

    while ti < t_segs.len() {
        if pi < p_segs.len() && p_segs[pi] == "**" {
            while pi < p_segs.len() && p_segs[pi] == "**" {
                pi += 1;
            }
            star_pi = Some(pi);
            star_ti = ti;
        } else if pi < p_segs.len() && glob_match_flat(p_segs[pi], t_segs[ti]) {
            pi += 1;
            ti += 1;
        } else if let Some(sp) = star_pi {
            star_ti += 1;
            ti = star_ti;
            pi = sp;
        } else {
            return false;
        }
    }
    while pi < p_segs.len() && p_segs[pi] == "**" {
        pi += 1;
    }
    pi == p_segs.len()
}

fn is_test_path(path: &str) -> bool {
    TEST_PATH_PATTERNS.iter().any(|p| glob_match_path(p, path))
}

fn normalize_hunk_line(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut prev_ws = false;
    for c in line.chars() {
        if c.is_ascii_whitespace() {
            if !prev_ws {
                out.push(' ');
                prev_ws = true;
            }
        } else {
            out.push(c.to_ascii_lowercase());
            prev_ws = false;
        }
    }
    out
}

fn record_hit(
    acc: &mut BTreeMap<String, FindingAcc>,
    category: &str,
    reason: &str,
    path: Option<&str>,
    symbol: Option<&str>,
) {
    let entry = acc
        .entry(category.to_string())
        .or_insert_with(|| FindingAcc {
            reason: reason.to_string(),
            paths: BTreeSet::new(),
            symbols: BTreeSet::new(),
        });
    if entry.reason.is_empty() && !reason.is_empty() {
        entry.reason = reason.to_string();
    }
    if let Some(p) = path
        && !p.is_empty()
    {
        entry.paths.insert(p.to_string());
    }
    if let Some(s) = symbol
        && !s.is_empty()
    {
        entry.symbols.insert(s.to_string());
    }
}

/// Classify all high-stakes categories triggered by a diff and its external impact graph.
pub(crate) fn classify_high_stakes(input: &StakesInput<'_>) -> Vec<HighStakesEntry> {
    let cfg = load_config(input.root);

    let disabled_categories: BTreeSet<String> = cfg
        .remove
        .categories
        .iter()
        .take(MAX_CONFIG_PATTERNS)
        .map(|c| c.trim().to_ascii_lowercase())
        .filter(|c| !c.is_empty())
        .collect();
    let suppressed_paths: Vec<&str> = cfg
        .remove
        .paths
        .iter()
        .take(MAX_CONFIG_PATTERNS)
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect();
    let suppressed_symbols: Vec<&str> = cfg
        .remove
        .symbols
        .iter()
        .take(MAX_CONFIG_PATTERNS)
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    let is_suppressed_path = |path: &str| {
        is_test_path(path)
            || suppressed_paths
                .iter()
                .any(|pat| glob_match_path(pat, path))
    };
    let is_suppressed_symbol = |sym: &str| {
        suppressed_symbols
            .iter()
            .any(|pat| glob_match_flat(pat, sym))
    };

    // Per path work done once, not once per rule: suppression and the normalized hunk lines.
    let diff_paths: Vec<(String, bool, Vec<String>)> = input
        .diff_files
        .iter()
        .map(|df| {
            let path = normalize_path(&df.path);
            let suppressed = is_suppressed_path(&path);
            let lines = if suppressed {
                Vec::new()
            } else {
                df.hunk_lines
                    .iter()
                    .map(|l| normalize_hunk_line(l))
                    .collect()
            };
            (path, suppressed, lines)
        })
        .collect();
    let untracked_paths: Vec<(String, bool)> = input
        .untracked_files
        .iter()
        .map(|p| normalize_path(p))
        .filter(|p| !p.is_empty())
        .map(|p| {
            let suppressed = is_suppressed_path(&p);
            (p, suppressed)
        })
        .collect();
    let changed_syms: Vec<(&str, String, bool)> = input
        .changed_symbols
        .iter()
        .map(|s| {
            let path = normalize_path(s.path);
            let suppressed = is_suppressed_path(&path) || is_suppressed_symbol(s.name);
            (s.name, path, suppressed)
        })
        .collect();

    let mut acc: BTreeMap<String, FindingAcc> = BTreeMap::new();

    // 1. Default pattern-based categories.
    for rule in DEFAULT_RULES {
        if disabled_categories.contains(rule.category) {
            continue;
        }
        for (path, suppressed, hunk_lines) in &diff_paths {
            if *suppressed {
                continue;
            }
            let path_hit = rule.paths.iter().any(|pat| glob_match_path(pat, path));
            let hunk_hit = !path_hit
                && !rule.hunk_keywords.is_empty()
                && hunk_lines
                    .iter()
                    .any(|line| rule.hunk_keywords.iter().any(|kw| line.contains(kw)));
            if path_hit || hunk_hit {
                record_hit(&mut acc, rule.category, rule.reason, Some(path), None);
            }
        }
        for (path, suppressed) in &untracked_paths {
            if *suppressed {
                continue;
            }
            if rule.paths.iter().any(|pat| glob_match_path(pat, path)) {
                record_hit(&mut acc, rule.category, rule.reason, Some(path), None);
            }
        }
        for (sym_name, sym_path, suppressed) in &changed_syms {
            if *suppressed {
                continue;
            }
            if rule
                .symbols
                .iter()
                .any(|pat| glob_match_flat(pat, sym_name))
            {
                record_hit(
                    &mut acc,
                    rule.category,
                    rule.reason,
                    Some(sym_path),
                    Some(sym_name),
                );
            }
        }
    }

    // 2. Default cross-crate public API category.
    if !disabled_categories.contains(CAT_CROSS_CRATE_API) {
        for sym in input.cross_crate_symbols {
            let sym_path = normalize_path(sym.path);
            if is_suppressed_path(&sym_path) || is_suppressed_symbol(sym.name) {
                continue;
            }
            record_hit(
                &mut acc,
                CAT_CROSS_CRATE_API,
                REASON_CROSS_CRATE_API,
                Some(&sym_path),
                Some(sym.name),
            );
        }
    }

    // 3. Project-configured custom rules (`high_stakes.add`).
    for rule in cfg.add.iter().take(MAX_CONFIG_RULES) {
        let raw_cat = rule.category.trim();
        if raw_cat.is_empty() {
            continue;
        }
        let category = canonical_default_category(raw_cat).unwrap_or(raw_cat);
        let reason = match rule.reason.trim() {
            "" => default_reason_for(category).unwrap_or(REASON_CUSTOM_DEFAULT),
            r => r,
        };
        let path_pats: Vec<&str> = rule
            .paths
            .iter()
            .take(MAX_CONFIG_PATTERNS)
            .map(|p| p.trim())
            .filter(|p| !p.is_empty())
            .collect();
        let sym_pats: Vec<&str> = rule
            .symbols
            .iter()
            .take(MAX_CONFIG_PATTERNS)
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect();

        if !path_pats.is_empty() {
            for (path, suppressed, _) in &diff_paths {
                if *suppressed {
                    continue;
                }
                if path_pats.iter().any(|pat| glob_match_path(pat, path)) {
                    record_hit(&mut acc, category, reason, Some(path), None);
                }
            }
            for (path, suppressed) in &untracked_paths {
                if *suppressed {
                    continue;
                }
                if path_pats.iter().any(|pat| glob_match_path(pat, path)) {
                    record_hit(&mut acc, category, reason, Some(path), None);
                }
            }
        }
        if !sym_pats.is_empty() {
            for (sym_name, sym_path, suppressed) in &changed_syms {
                if *suppressed {
                    continue;
                }
                if sym_pats.iter().any(|pat| glob_match_flat(pat, sym_name)) {
                    record_hit(&mut acc, category, reason, Some(sym_path), Some(sym_name));
                }
            }
        }
    }

    acc.into_iter()
        .map(|(category, f)| HighStakesEntry {
            category,
            reason: f.reason,
            paths: f.paths.into_iter().collect(),
            symbols: f.symbols.into_iter().collect(),
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DiffHunk, DiffStatus};

    fn diff_file(path: &str, hunk_lines: &[&str]) -> DiffFile {
        DiffFile {
            path: path.to_string(),
            status: DiffStatus::Modified,
            hunks: vec![DiffHunk {
                old_start: 1,
                old_count: 1,
                new_start: 1,
                new_count: 1,
            }],
            hunk_lines: hunk_lines.iter().map(|s| (*s).to_string()).collect(),
        }
    }

    #[test]
    fn glob_matcher_handles_wildcards_doublestar_and_case() {
        assert!(glob_match_path(
            "crates/sqlcipher-rust/**",
            "crates/sqlcipher-rust/src/lib.rs"
        ));
        assert!(glob_match_path(
            "crates/sqlcipher-rust/**",
            "CRATES/SQLCIPHER-RUST/Cargo.toml"
        ));
        assert!(!glob_match_path(
            "crates/sqlcipher-rust/**",
            "crates/sqlcipher-rust-alt/src/lib.rs"
        ));

        assert!(glob_match_path("src/billing/**", "src/billing/fee.rs"));
        assert!(glob_match_path("src/billing/**", "src/billing/v2/fee.rs"));
        assert!(!glob_match_path(
            "src/billing/**",
            "other/src/billing/fee.rs"
        ));

        assert!(glob_match_path("src/billing/*", "src/billing/fee.rs"));
        assert!(!glob_match_path("src/billing/*", "src/billing/v2/fee.rs"));

        assert!(glob_match_path("*.sql", "db/migrations/001_init.sql"));
        assert!(!glob_match_path("*.sql", "db/migrations/001_init.sql.bak"));
        assert!(glob_match_path("*migration*", "db/migrations/001.rs"));
        assert!(glob_match_path("*_test.*", "src/user_test.rs"));
        assert!(glob_match_path("*.test.*", "web/src/app.test.ts"));
        assert!(glob_match_path("tests/**", "tests/code.rs"));
        assert!(glob_match_path("**/migrations/*.sql", "migrations/001.sql"));
        assert!(glob_match_path(
            "**/migrations/*.sql",
            "a/b/migrations/001.sql"
        ));

        assert!(glob_match_flat("compute_fee*", "compute_fee_cents"));
        assert!(glob_match_flat("compute_fee*", "COMPUTE_FEE"));
        assert!(!glob_match_flat("compute_fee*", "recompute_fee"));
        assert!(glob_match_flat("delete_temp_*", "delete_temp_dir"));
        assert!(!glob_match_flat("delete_temp_*", "delete_user"));
    }

    #[test]
    fn package_root_groups_crates_packages_and_root_src() {
        assert_eq!(package_root("crates/code/src/lib.rs"), "crates/code");
        assert_eq!(package_root("crates/code/src/stakes.rs"), "crates/code");
        assert_eq!(package_root("crates/core/src/lib.rs"), "crates/core");
        assert_eq!(package_root("packages/ui/src/btn.ts"), "packages/ui");
        assert_eq!(package_root("src/app.rs"), "src");
        assert_eq!(package_root("src/sub/handler.rs"), "src");
        assert_eq!(package_root("core.py"), ".");
    }

    #[test]
    fn storage_schema_triggers_on_paths_and_hunks_but_not_ordinary_edits() {
        let hit_path = [diff_file("db/migrations/004_users.sql", &[])];
        let out = classify_high_stakes(&StakesInput {
            root: None,
            diff_files: &hit_path,
            untracked_files: &[],
            changed_symbols: &[],
            cross_crate_symbols: &[],
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].category, CAT_STORAGE_SCHEMA);
        assert_eq!(out[0].paths, vec!["db/migrations/004_users.sql"]);

        let hit_hunk = [diff_file(
            "src/store.rs",
            &["CREATE TABLE sessions (id INT);"],
        )];
        let out_hunk = classify_high_stakes(&StakesInput {
            root: None,
            diff_files: &hit_hunk,
            untracked_files: &[],
            changed_symbols: &[],
            cross_crate_symbols: &[],
        });
        assert_eq!(out_hunk.len(), 1);
        assert_eq!(out_hunk[0].category, CAT_STORAGE_SCHEMA);

        let clean = [diff_file("src/math.rs", &["let sum = a + b;"])];
        let out_clean = classify_high_stakes(&StakesInput {
            root: None,
            diff_files: &clean,
            untracked_files: &[],
            changed_symbols: &[ChangedSymbolInfo {
                name: "add",
                path: "src/math.rs",
            }],
            cross_crate_symbols: &[],
        });
        assert!(out_clean.is_empty());
    }

    #[test]
    fn data_deletion_excludes_pure_test_paths_by_default() {
        let test_files = [
            diff_file("tests/delete_records.rs", &[]),
            diff_file("src/purge_test.rs", &[]),
            diff_file("web/wipe.test.ts", &[]),
        ];
        let out = classify_high_stakes(&StakesInput {
            root: None,
            diff_files: &test_files,
            untracked_files: &[],
            changed_symbols: &[ChangedSymbolInfo {
                name: "delete_all",
                path: "tests/delete_records.rs",
            }],
            cross_crate_symbols: &[],
        });
        assert!(
            out.is_empty(),
            "test paths must not trigger defaults: {out:?}"
        );
    }

    #[test]
    fn malformed_config_falls_back_to_defaults_safely() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".footnote-impact.json"), "{not valid json").unwrap();
        let files = [diff_file("src/auth/secrets.rs", &[])];
        let out = classify_high_stakes(&StakesInput {
            root: Some(dir.path()),
            diff_files: &files,
            untracked_files: &[],
            changed_symbols: &[],
            cross_crate_symbols: &[],
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].category, CAT_SECRET_HANDLING);
    }

    #[test]
    fn config_add_and_remove_override_defaults() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join(".footnote-impact.json"),
            r#"{
                "high_stakes": {
                    "add": [
                        {
                            "category": "billing",
                            "reason": "billing math requires plan review",
                            "paths": ["src/billing/**"],
                            "symbols": ["compute_fee*"]
                        }
                    ],
                    "remove": {
                        "categories": ["data_deletion"],
                        "paths": ["src/generated/**"],
                        "symbols": ["encrypt_demo_*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let files = [
            diff_file("src/billing/invoice.rs", &[]),
            diff_file("src/cleanup/purge.rs", &[]),
            diff_file("src/generated/secret_stub.rs", &[]),
            diff_file("src/demo.rs", &[]),
        ];
        let syms = [
            ChangedSymbolInfo {
                name: "compute_fee_cents",
                path: "src/billing/invoice.rs",
            },
            ChangedSymbolInfo {
                name: "encrypt_demo_text",
                path: "src/demo.rs",
            },
        ];
        let out = classify_high_stakes(&StakesInput {
            root: Some(dir.path()),
            diff_files: &files,
            untracked_files: &[],
            changed_symbols: &syms,
            cross_crate_symbols: &[],
        });
        assert_eq!(out.len(), 1, "{out:?}");
        assert_eq!(out[0].category, "billing");
        assert_eq!(out[0].reason, "billing math requires plan review");
        assert_eq!(out[0].paths, vec!["src/billing/invoice.rs"]);
        assert_eq!(out[0].symbols, vec!["compute_fee_cents"]);
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_config_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_cfg = outside.join("impact.json");
        std::fs::write(
            &outside_cfg,
            r#"{"high_stakes":{"remove":{"categories":["secret_handling"]}}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_cfg, repo.join(".footnote-impact.json")).unwrap();

        let files = [diff_file("src/secrets.rs", &[])];
        let out = classify_high_stakes(&StakesInput {
            root: Some(&repo),
            diff_files: &files,
            untracked_files: &[],
            changed_symbols: &[],
            cross_crate_symbols: &[],
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].category, CAT_SECRET_HANDLING);
    }

    #[cfg(windows)]
    #[test]
    fn symlinked_config_is_refused_when_available() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let outside_cfg = outside.join("impact.json");
        std::fs::write(
            &outside_cfg,
            r#"{"high_stakes":{"remove":{"categories":["secret_handling"]}}}"#,
        )
        .unwrap();
        let cfg_link = repo.join(".footnote-impact.json");
        if std::os::windows::fs::symlink_file(&outside_cfg, &cfg_link).is_err() {
            // Fall back to a directory junction (no admin rights needed); safe_read_source refuses reparse points.
            let status = std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(&cfg_link)
                .arg(&outside)
                .status()
                .expect("create windows directory junction");
            assert!(status.success(), "mklink /J failed");
        }
        let files = [diff_file("src/secrets.rs", &[])];
        let out = classify_high_stakes(&StakesInput {
            root: Some(&repo),
            diff_files: &files,
            untracked_files: &[],
            changed_symbols: &[],
            cross_crate_symbols: &[],
        });
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].category, CAT_SECRET_HANDLING);
    }

    fn seed_stakes_db(
        db: &Path,
        files: &[(i64, &str)],
        symbols: &[(i64, &str, i64, i64, i64)],
        refs: &[(i64, i64, i64, i64)],
    ) {
        let c = rusqlite::Connection::open(db).unwrap();
        c.execute_batch(crate::SCHEMA).unwrap();
        c.execute(
            "INSERT INTO meta(key, value) VALUES ('root', 'repo'), ('origin', 'compiler')",
            [],
        )
        .unwrap();
        for &(id, path) in files {
            c.execute(
                "INSERT INTO files(id, path, sha256) VALUES (?1, ?2, 'h')",
                rusqlite::params![id, path],
            )
            .unwrap();
        }
        for &(id, name, file_id, line, end_line) in symbols {
            c.execute(
                "INSERT INTO symbols(id, scip, name, kind, signature, file_id, line, end_line)
                 VALUES (?1, ?2, ?3, 'function', ?3, ?4, ?5, ?6)",
                rusqlite::params![id, format!("s{id}"), name, file_id, line, end_line],
            )
            .unwrap();
        }
        for &(sym_id, file_id, line, caller_id) in refs {
            c.execute(
                "INSERT INTO refs(symbol_id, file_id, line, caller_id, origin)
                 VALUES (?1, ?2, ?3, ?4, 'compiler')",
                rusqlite::params![sym_id, file_id, line, caller_id],
            )
            .unwrap();
        }
    }

    fn single_file_diff(path: &str, line: i64, body: &str) -> Vec<DiffFile> {
        crate::parse_unified_diff(&format!(
            "diff --git a/{path} b/{path}\n--- a/{path}\n+++ b/{path}\n@@ -{line},1 +{line},1 @@\n-old\n+{body}\n"
        ))
    }

    fn assert_triggers_category(out: &Value, expected: &str) {
        assert_eq!(out["needs_plan_review"], json!(true), "{out}");
        let entries = out["high_stakes"].as_array().unwrap();
        let hit = entries
            .iter()
            .find(|e| e["category"] == expected)
            .unwrap_or_else(|| panic!("expected category {expected} in {out}"));
        assert_eq!(hit["notice"], json!(HIGH_STAKES_NOTICE), "{hit}");
        assert!(
            !hit["reason"].as_str().unwrap_or("").is_empty(),
            "reason must be non-empty: {hit}"
        );
        assert!(
            out["counts"]["high_stakes"].as_u64().unwrap() >= entries.len() as u64,
            "{out}"
        );
    }

    fn assert_no_high_stakes(out: &Value) {
        assert_eq!(out["needs_plan_review"], json!(false), "{out}");
        assert_eq!(out["high_stakes"], json!([]), "{out}");
        assert_eq!(out["counts"]["high_stakes"], json!(0), "{out}");
    }

    #[test]
    fn impact_from_diff_flags_all_six_default_high_stakes_categories_and_ignores_benign_diffs() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("code.db");
        seed_stakes_db(
            &db,
            &[
                (1, "src/store.rs"),
                (2, "src/math.rs"),
                (3, "crates/core/src/lib.rs"),
                (4, "crates/app/src/main.rs"),
                (5, "crates/core/src/internal.rs"),
                (6, "tests/core_test.rs"),
                (7, "src/protocol.rs"),
                (8, "crates/sqlcipher-rust/src/lib.rs"),
                (9, "src/auth/secrets.rs"),
                (10, "src/cleanup/purge.rs"),
                (11, "tests/delete_test.rs"),
            ],
            &[
                (101, "init_store", 1, 1, 10),
                (102, "add_numbers", 2, 1, 10),
                (103, "public_api", 3, 1, 10),
                (104, "crate_only_helper", 3, 12, 20),
                (105, "run_app", 4, 1, 10),
                (106, "internal_use", 5, 1, 10),
                (107, "test_helper", 6, 1, 10),
                (108, "WIRE_VERSION", 7, 1, 10),
                (109, "encrypt_page", 8, 1, 10),
                (110, "load_api_key", 9, 1, 10),
                (111, "delete_records", 10, 1, 10),
                (112, "delete_fixture", 11, 1, 10),
            ],
            &[
                // Cross-crate caller for `public_api`.
                (103, 4, 5, 105),
                // Same-crate + test-only callers for `crate_only_helper`.
                (104, 5, 5, 106),
                (104, 6, 5, 107),
            ],
        );

        let benign = single_file_diff("src/math.rs", 5, "let sum = a + b;");

        // 1. storage_schema: trigger (hunk SQL keyword + untracked migration) vs non-trigger.
        let schema_hunk = single_file_diff("src/store.rs", 5, "CREATE TABLE sessions (id INT);");
        let out = crate::impact_from_diff(&db, None, &schema_hunk, None, &[], 3, 50).unwrap();
        assert_triggers_category(&out, CAT_STORAGE_SCHEMA);
        let untracked_sql = crate::impact_from_diff(
            &db,
            None,
            &[],
            None,
            &["db/migrations/001.sql".into()],
            3,
            50,
        )
        .unwrap();
        assert_triggers_category(&untracked_sql, CAT_STORAGE_SCHEMA);
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &benign, None, &[], 3, 50).unwrap(),
        );

        // 2. cross_crate_public_api: trigger vs same-crate/test-only non-trigger.
        let cross_diff = single_file_diff("crates/core/src/lib.rs", 5, "pub fn public_api() {}");
        let cross_out = crate::impact_from_diff(&db, None, &cross_diff, None, &[], 3, 50).unwrap();
        assert_triggers_category(&cross_out, CAT_CROSS_CRATE_API);
        let same_crate_diff =
            single_file_diff("crates/core/src/lib.rs", 15, "fn crate_only_helper() {}");
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &same_crate_diff, None, &[], 3, 50).unwrap(),
        );

        // 3. wire_or_disk_format: trigger vs non-trigger.
        let wire_diff = single_file_diff("src/protocol.rs", 5, "pub const WIRE_VERSION: u32 = 2;");
        assert_triggers_category(
            &crate::impact_from_diff(&db, None, &wire_diff, None, &[], 3, 50).unwrap(),
            CAT_WIRE_OR_DISK_FORMAT,
        );
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &benign, None, &[], 3, 50).unwrap(),
        );

        // 4. encryption: trigger vs non-trigger.
        let enc_diff = single_file_diff(
            "crates/sqlcipher-rust/src/lib.rs",
            5,
            "fn encrypt_page() {}",
        );
        assert_triggers_category(
            &crate::impact_from_diff(&db, None, &enc_diff, None, &[], 3, 50).unwrap(),
            CAT_ENCRYPTION,
        );
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &benign, None, &[], 3, 50).unwrap(),
        );

        // 5. secret_handling: trigger vs non-trigger.
        let sec_diff = single_file_diff("src/auth/secrets.rs", 5, "fn load_api_key() {}");
        assert_triggers_category(
            &crate::impact_from_diff(&db, None, &sec_diff, None, &[], 3, 50).unwrap(),
            CAT_SECRET_HANDLING,
        );
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &benign, None, &[], 3, 50).unwrap(),
        );

        // 6. data_deletion: trigger vs pure test path non-trigger.
        let del_diff = single_file_diff("src/cleanup/purge.rs", 5, "fn delete_records() {}");
        assert_triggers_category(
            &crate::impact_from_diff(&db, None, &del_diff, None, &[], 3, 50).unwrap(),
            CAT_DATA_DELETION,
        );
        let test_del_diff = single_file_diff("tests/delete_test.rs", 5, "fn delete_fixture() {}");
        assert_no_high_stakes(
            &crate::impact_from_diff(&db, None, &test_del_diff, None, &[], 3, 50).unwrap(),
        );
    }

    #[test]
    fn impact_from_diff_respects_project_config_and_enforces_high_stakes_budget() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        let db = dir.path().join("code.db");
        seed_stakes_db(
            &db,
            &[
                (1, "src/billing/fee.rs"),
                (2, "src/cleanup/purge.rs"),
                (3, "src/generated/secret_stub.rs"),
                (4, "src/demo.rs"),
                (5, "src/custom_ddl/v1.rs"),
            ],
            &[
                (10, "compute_fee_cents", 1, 1, 10),
                (11, "delete_records", 2, 1, 10),
                (12, "load_secret", 3, 1, 10),
                (13, "encrypt_demo_val", 4, 1, 10),
                (14, "apply_v1", 5, 1, 10),
            ],
            &[],
        );
        std::fs::write(
            repo.join(".footnote-impact.json"),
            r#"{
                "high_stakes": {
                    "add": [
                        {
                            "category": "billing",
                            "reason": "billing math requires plan review",
                            "paths": ["src/billing/**"],
                            "symbols": ["compute_fee*"]
                        },
                        {
                            "category": "storage_schema",
                            "paths": ["src/custom_ddl/**"]
                        }
                    ],
                    "remove": {
                        "categories": ["data_deletion"],
                        "paths": ["src/generated/**"],
                        "symbols": ["encrypt_demo_*"]
                    }
                }
            }"#,
        )
        .unwrap();

        let mut diff = single_file_diff("src/billing/fee.rs", 5, "fn compute_fee_cents() {}");
        diff.extend(single_file_diff(
            "src/cleanup/purge.rs",
            5,
            "fn delete_records() {}",
        ));
        diff.extend(single_file_diff(
            "src/generated/secret_stub.rs",
            5,
            "fn load_secret() {}",
        ));
        diff.extend(single_file_diff(
            "src/demo.rs",
            5,
            "fn encrypt_demo_val() {}",
        ));
        diff.extend(single_file_diff(
            "src/custom_ddl/v1.rs",
            5,
            "fn apply_v1() {}",
        ));

        let out = crate::impact_from_diff(&db, Some(&repo), &diff, None, &[], 3, 50).unwrap();
        assert_triggers_category(&out, "billing");
        assert_triggers_category(&out, CAT_STORAGE_SCHEMA);
        assert_eq!(out["high_stakes"].as_array().unwrap().len(), 2, "{out}");
        assert_eq!(out["counts"]["high_stakes"], json!(2), "{out}");

        // Budget test: 25 custom categories and 15 files in one category stay within limit.min(20) and 10.
        let mut rules = Vec::new();
        let mut many_diff = Vec::new();
        for i in 0..25 {
            let p = format!("src/zone_{i:02}/item.rs");
            rules.push(json!({
                "category": format!("custom_{i:02}"),
                "reason": format!("custom rule {i:02}"),
                "paths": [format!("src/zone_{i:02}/**")]
            }));
            many_diff.extend(single_file_diff(&p, 1, "let x = 1;"));
        }
        let mut wide_paths = Vec::new();
        for i in 0..15 {
            wide_paths.push(format!("src/secrets_{i:02}.rs"));
        }
        std::fs::write(
            repo.join(".footnote-impact.json"),
            serde_json::to_string(&json!({ "high_stakes": { "add": rules } })).unwrap(),
        )
        .unwrap();

        let big_out =
            crate::impact_from_diff(&db, Some(&repo), &many_diff, None, &wide_paths, 3, 50)
                .unwrap();
        assert_eq!(big_out["needs_plan_review"], json!(true));
        assert_eq!(big_out["high_stakes"].as_array().unwrap().len(), 20);
        assert_eq!(big_out["counts"]["high_stakes"], json!(26));

        let tight_out =
            crate::impact_from_diff(&db, Some(&repo), &many_diff, None, &wide_paths, 3, 3).unwrap();
        assert_eq!(tight_out["needs_plan_review"], json!(true));
        assert_eq!(tight_out["high_stakes"].as_array().unwrap().len(), 3);
        assert_eq!(tight_out["counts"]["high_stakes"], json!(26));

        let secret_only =
            crate::impact_from_diff(&db, Some(&repo), &[], None, &wide_paths, 3, 50).unwrap();
        assert_triggers_category(&secret_only, CAT_SECRET_HANDLING);
        assert_eq!(
            secret_only["high_stakes"][0]["paths"]
                .as_array()
                .unwrap()
                .len(),
            10,
            "{secret_only}"
        );
    }

    #[test]
    fn custom_add_rules_honor_suppressed_paths_and_remove_exclusions() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path();
        std::fs::write(
            repo.join(".footnote-impact.json"),
            serde_json::to_string(&json!({
                "high_stakes": {
                    "add": [{
                        "category": "billing",
                        "reason": "Billing logic",
                        "paths": ["**/billing/**"],
                        "symbols": ["charge_*"]
                    }],
                    "remove": {
                        "paths": ["src/billing/excluded.rs"],
                        "symbols": ["charge_ignored"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let files = vec![
            diff_file("tests/billing/payment_test.rs", &["+fn charge_test() {}"]),
            diff_file("src/billing/excluded.rs", &["+fn charge_live() {}"]),
            diff_file("src/billing/live.rs", &["+fn charge_ok() {}"]),
        ];
        let untracked = vec![
            "tests/billing/new_test.rs".to_string(),
            "src/billing/excluded.rs".to_string(),
        ];
        let syms = vec![
            ChangedSymbolInfo {
                name: "charge_test",
                path: "tests/billing/payment_test.rs",
            },
            ChangedSymbolInfo {
                name: "charge_ignored",
                path: "src/billing/live.rs",
            },
            ChangedSymbolInfo {
                name: "charge_ok",
                path: "src/billing/live.rs",
            },
        ];

        let entries = classify_high_stakes(&StakesInput {
            root: Some(repo),
            diff_files: &files,
            untracked_files: &untracked,
            changed_symbols: &syms,
            cross_crate_symbols: &[],
        });

        let billing = entries
            .iter()
            .find(|e| e.category == "billing")
            .expect("non-suppressed billing path and symbol should still match");
        assert_eq!(billing.paths, vec!["src/billing/live.rs"]);
        assert_eq!(billing.symbols, vec!["charge_ok"]);
    }
}
