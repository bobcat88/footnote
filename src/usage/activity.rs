use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

/// Structural session metadata kept for activity classification (never prompt or answer text).
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct SessionMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) branch: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) labels: Vec<String>,
}

pub(super) const MAX_META_LABELS: usize = 16;
pub(super) const MAX_META_CWD_LEN: usize = 512;
pub(super) const MAX_META_BRANCH_LEN: usize = 128;
pub(super) const MAX_META_LABEL_LEN: usize = 64;

pub(super) fn clean_meta_str(raw: &str, max_bytes: usize) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut end = trimmed.len().min(max_bytes);
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let bounded = trimmed[..end].trim();
    (!bounded.is_empty()).then(|| bounded.to_string())
}

impl SessionMeta {
    pub(super) fn set_cwd(&mut self, raw: &str) {
        if let Some(s) = clean_meta_str(raw, MAX_META_CWD_LEN) {
            self.cwd = Some(s);
        }
    }

    pub(super) fn set_branch(&mut self, raw: &str) {
        if let Some(s) = clean_meta_str(raw, MAX_META_BRANCH_LEN) {
            self.branch = Some(s);
        }
    }

    pub(super) fn add_label(&mut self, raw: &str) {
        if self.labels.len() >= MAX_META_LABELS {
            return;
        }
        let Some(s) = clean_meta_str(raw, MAX_META_LABEL_LEN) else {
            return;
        };
        if !self.labels.iter().any(|l| l.eq_ignore_ascii_case(&s)) {
            self.labels.push(s);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ActivityRule {
    pub(super) cwd: Vec<String>,
    pub(super) branch: Vec<String>,
    pub(super) label: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ActivityRules {
    pub(super) reviewing: ActivityRule,
    pub(super) experimenting: ActivityRule,
    pub(super) building: ActivityRule,
}

impl Default for ActivityRules {
    fn default() -> Self {
        let v = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect();
        Self {
            reviewing: ActivityRule {
                label: v(&[
                    "review",
                    "reviewer",
                    "code-review",
                    "pr-review",
                    "mr-review",
                    "audit",
                    "critic",
                ]),
                branch: v(&["review/", "pr-", "mr-", "audit/"]),
                cwd: v(&["review", "reviews"]),
            },
            experimenting: ActivityRule {
                label: v(&[
                    "research",
                    "experiment",
                    "explore",
                    "spike",
                    "bench",
                    "benchmark",
                    "eval",
                    "prototype",
                ]),
                branch: v(&[
                    "exp/",
                    "experiment/",
                    "spike/",
                    "research/",
                    "bench/",
                    "poc/",
                    "proto/",
                ]),
                cwd: v(&[
                    "scratch",
                    "sandbox",
                    "spike",
                    "exp",
                    "experiment",
                    "experiments",
                    "bench",
                    "lab",
                    "playground",
                    "tmp",
                    "temp",
                ]),
            },
            building: ActivityRule {
                label: v(&[
                    "build",
                    "builder",
                    "implement",
                    "implementation",
                    "coder",
                    "dev",
                    "fix",
                    "worker",
                ]),
                branch: v(&[
                    "feat/",
                    "fix/",
                    "perf/",
                    "refactor/",
                    "chore/",
                    "ci/",
                    "build/",
                    "docs/",
                    "test/",
                    "release/",
                    "hotfix/",
                ]),
                cwd: v(&["wt", "worktree", "worktrees", "build"]),
            },
        }
    }
}

pub(super) fn cwd_matches(cwd: &str, pattern: &str) -> bool {
    let norm_cwd = cwd.replace('\\', "/").to_ascii_lowercase();
    let norm_pat = pattern.replace('\\', "/").to_ascii_lowercase();
    let cwd_segs: Vec<&str> = norm_cwd.split('/').filter(|s| !s.is_empty()).collect();
    let pat_segs: Vec<&str> = norm_pat.split('/').filter(|s| !s.is_empty()).collect();
    if pat_segs.is_empty() || pat_segs.len() > cwd_segs.len() {
        return false;
    }
    cwd_segs
        .windows(pat_segs.len())
        .any(|w| w == pat_segs.as_slice())
}

pub(super) fn branch_matches(branch: &str, pattern: &str) -> bool {
    let branch = branch.trim().replace('\\', "/").to_ascii_lowercase();
    let pat = pattern.trim().replace('\\', "/").to_ascii_lowercase();
    if branch.is_empty() || pat.is_empty() {
        return false;
    }
    if pat.ends_with('/') || pat.ends_with('-') {
        branch.starts_with(&pat)
            || branch
                .match_indices('/')
                .any(|(i, _)| branch[i + 1..].starts_with(&pat))
    } else {
        branch == pat || branch.split('/').any(|seg| seg == pat)
    }
}

pub(super) fn label_matches(label: &str, pattern: &str) -> bool {
    let label = label.trim().to_ascii_lowercase();
    let pat = pattern.trim().to_ascii_lowercase();
    if label.is_empty() || pat.is_empty() {
        return false;
    }
    if label == pat {
        return true;
    }
    let sep = |c: char| matches!(c, '-' | '_' | ' ' | '/' | ':');
    let label_tokens: Vec<&str> = label.split(sep).filter(|s| !s.is_empty()).collect();
    let pat_tokens: Vec<&str> = pat.split(sep).filter(|s| !s.is_empty()).collect();
    if pat_tokens.is_empty() || pat_tokens.len() > label_tokens.len() {
        return false;
    }
    label_tokens
        .windows(pat_tokens.len())
        .any(|w| w == pat_tokens.as_slice())
}

impl ActivityRule {
    pub(super) fn matches(&self, meta: &SessionMeta) -> bool {
        if meta
            .labels
            .iter()
            .any(|l| self.label.iter().any(|p| label_matches(l, p)))
        {
            return true;
        }
        if let Some(branch) = &meta.branch
            && self.branch.iter().any(|p| branch_matches(branch, p))
        {
            return true;
        }
        if let Some(cwd) = &meta.cwd
            && self.cwd.iter().any(|p| cwd_matches(cwd, p))
        {
            return true;
        }
        false
    }

    pub(super) fn apply_override(&mut self, cfg: &Value) {
        let Some(obj) = cfg.as_object() else {
            return;
        };
        let parse_list = |key: &str| -> Option<Vec<String>> {
            let arr = obj.get(key)?.as_array()?;
            if !arr.iter().all(Value::is_string) {
                return None;
            }
            Some(
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        };
        if let Some(v) = parse_list("cwd") {
            self.cwd = v;
        }
        if let Some(v) = parse_list("branch") {
            self.branch = v;
        }
        if let Some(v) = parse_list("label") {
            self.label = v;
        }
    }
}

impl ActivityRules {
    pub(super) fn classify(&self, meta: &SessionMeta) -> &'static str {
        if self.reviewing.matches(meta) {
            "reviewing"
        } else if self.experimenting.matches(meta) {
            "experimenting"
        } else if self.building.matches(meta) {
            "building"
        } else {
            "unclassified"
        }
    }
}

pub(super) fn load_activity_rules(state: &Path) -> ActivityRules {
    let mut rules = ActivityRules::default();
    let settings = footnote_core::config::product_settings(state, "usage").unwrap_or(Value::Null);
    let Some(cfg) = settings.get("activity_rules").and_then(Value::as_object) else {
        return rules;
    };
    if let Some(v) = cfg.get("reviewing") {
        rules.reviewing.apply_override(v);
    }
    if let Some(v) = cfg.get("experimenting") {
        rules.experimenting.apply_override(v);
    }
    if let Some(v) = cfg.get("building") {
        rules.building.apply_override(v);
    }
    rules
}
