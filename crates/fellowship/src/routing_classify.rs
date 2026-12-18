// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Deterministic, pure, zero-network task difficulty classifier (#263).
//!
//! Combines keyword cues (including guardrail floors for security, safety, review, encryption, and
//! destructive operations) with structural shape signals (`named_paths`, `tool_count` / `tool_mix`,
//! `plan_present`, `context_tokens`, and optional Code Graph `blast_radius`) to classify a task into
//! [`Tier::Mechanical`], [`Tier::Executor`], or [`Tier::Reasoning`].

use crate::{Classification, Tier};
use serde::{Deserialize, Serialize};

/// Structural shape of a task, used alongside the task text to classify difficulty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskShape {
    /// Number of file/symbol paths explicitly named in the task.
    #[serde(default)]
    pub named_paths: usize,
    /// Number of tools expected or invoked.
    #[serde(default)]
    pub tool_count: usize,
    /// Distinct tool names involved in the task.
    #[serde(default)]
    pub tool_mix: Vec<String>,
    /// Whether an explicit multi-step plan is already present.
    #[serde(default)]
    pub plan_present: bool,
    /// Approximate context size in tokens.
    #[serde(default)]
    pub context_tokens: usize,
    /// Optional Code Graph blast radius (impacted symbols/files) when paths are named.
    #[serde(default)]
    pub blast_radius: Option<usize>,
}

/// Classification output with the chosen [`Tier`], guardrail floor flag, summary reason, and
/// deterministic signal list explaining why that tier was chosen.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[must_use]
pub struct DetailedClassification {
    pub tier: Tier,
    /// A guardrail floor applied: security, safety, encryption, review, or destructive work is
    /// raised to [`Tier::Reasoning`] here.
    pub floor: bool,
    pub reason: String,
    pub signals: Vec<String>,
}

impl From<DetailedClassification> for Classification {
    fn from(value: DetailedClassification) -> Self {
        Self {
            tier: value.tier,
            floor: value.floor,
            reason: value.reason,
        }
    }
}

const FLOOR: &[&str] = &[
    "security",
    "safety",
    "vulnerability",
    "exploit",
    "auth",
    "authentication",
    "secret",
    "secrets",
    "credential",
    "credentials",
    "encryption",
    "decrypt",
    "review",
    "audit",
    "destructive",
    "force-push",
    "rm -rf",
    "drop table",
    "delete data",
    "data loss",
    "production",
];

const REASONING: &[&str] = &[
    "design",
    "architecture",
    "investigate",
    "root cause",
    "why",
    "debug",
    "race",
    "deadlock",
    "flaky",
    "plan",
    "research",
    "benchmark",
    "trade-off",
    "tradeoff",
    "refactor",
    "performance",
    "regression",
    "epic",
    "migrate",
    "migration",
    "concurrency",
    "leak",
    "intermittent",
];

const MECHANICAL: &[&str] = &[
    "rename",
    "typo",
    "typos",
    "bump",
    "format",
    "formatting",
    "fmt",
    "lint",
    "clippy",
    "comment",
    "comments",
    "docstring",
    "readme",
    "label",
    "labels",
    "changelog",
    "spelling",
    "reword",
    "wording",
    "whitespace",
    "link",
    "links",
];

/// Above this character count a task is treated as long-horizon whatever its words say.
pub const LONG_TASK_CHARS: usize = 1500;
/// A mechanical cue only counts on a short task.
pub const SHORT_TASK_CHARS: usize = 300;

/// Code Graph blast radius at or above which the task escalates to `Reasoning`.
pub const BLAST_RADIUS_REASONING: usize = 15;
/// Code Graph blast radius at or above which the task is at least `Executor`.
pub const BLAST_RADIUS_EXECUTOR: usize = 5;
/// Context token count at or above which the task escalates to `Reasoning`.
pub const CONTEXT_TOKENS_REASONING: usize = 16_000;
/// Context token count at or above which the task is at least `Executor`.
pub const CONTEXT_TOKENS_EXECUTOR: usize = 4_000;
/// Named path count at or above which the task escalates to `Reasoning`.
pub const NAMED_PATHS_REASONING: usize = 6;
/// Named path count at or above which the task is at least `Executor`.
pub const NAMED_PATHS_EXECUTOR: usize = 2;
/// Effective tool count at or above which the task escalates to `Reasoning`.
pub const TOOLS_REASONING: usize = 5;
/// Effective tool count at or above which the task is at least `Executor`.
pub const TOOLS_EXECUTOR: usize = 2;

/// Classify a task from text alone using default (empty) structural shape.
pub fn classify_text(task: &str) -> DetailedClassification {
    classify_with_shape(task, &TaskShape::default())
}

/// Classify a task deterministically from its text and structural shape. Pure, zero-network, zero-LLM.
pub fn classify_with_shape(task: &str, shape: &TaskShape) -> DetailedClassification {
    let trimmed = task.trim();
    let lower: std::borrow::Cow<'_, str> = if trimmed.is_empty() {
        std::borrow::Cow::Borrowed("")
    } else if trimmed.is_ascii() && !trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        std::borrow::Cow::Borrowed(trimmed)
    } else {
        std::borrow::Cow::Owned(trimmed.to_lowercase())
    };
    let words: Vec<&str> = if lower.is_empty() {
        Vec::new()
    } else {
        lower
            .split(|c: char| !(c.is_alphanumeric() || c == '-'))
            .filter(|w| !w.is_empty())
            .collect()
    };

    let hit = |cues: &[&'static str]| -> Option<&'static str> {
        if lower.is_empty() {
            return None;
        }
        cues.iter().copied().find(|&c| {
            if c.contains(' ') {
                lower.contains(c)
            } else if c.contains('-') {
                words.contains(&c)
            } else {
                words
                    .iter()
                    .any(|w| *w == c || w.split('-').any(|part| part == c))
            }
        })
    };

    let mut signals = Vec::new();
    let effective_tools = shape.tool_count.max(shape.tool_mix.len());

    // 1. Guardrail floor keywords always win and raise to Reasoning.
    if let Some(c) = hit(FLOOR) {
        signals.push(format!("guardrail_floor:{c}"));
        return DetailedClassification {
            tier: Tier::Reasoning,
            floor: true,
            reason: format!("guardrail floor: `{c}`"),
            signals,
        };
    }

    // 2. Collect structural escalation signals.
    let mut reasoning_reason: Option<String> = None;
    let mut executor_floor_reason: Option<String> = None;

    if let Some(radius) = shape.blast_radius {
        if radius >= BLAST_RADIUS_REASONING {
            signals.push(format!("blast_radius_reasoning:{radius}"));
            reasoning_reason.get_or_insert_with(|| {
                format!("high blast radius ({radius} >= {BLAST_RADIUS_REASONING})")
            });
        } else if radius >= BLAST_RADIUS_EXECUTOR {
            signals.push(format!("blast_radius_executor:{radius}"));
            executor_floor_reason.get_or_insert_with(|| {
                format!("moderate blast radius ({radius} >= {BLAST_RADIUS_EXECUTOR})")
            });
        }
    }

    if shape.context_tokens >= CONTEXT_TOKENS_REASONING {
        signals.push(format!("context_tokens_reasoning:{}", shape.context_tokens));
        reasoning_reason.get_or_insert_with(|| {
            format!(
                "large context ({} >= {CONTEXT_TOKENS_REASONING} tokens)",
                shape.context_tokens
            )
        });
    } else if shape.context_tokens >= CONTEXT_TOKENS_EXECUTOR {
        signals.push(format!("context_tokens_executor:{}", shape.context_tokens));
        executor_floor_reason.get_or_insert_with(|| {
            format!(
                "moderate context ({} >= {CONTEXT_TOKENS_EXECUTOR} tokens)",
                shape.context_tokens
            )
        });
    }

    if shape.named_paths >= NAMED_PATHS_REASONING {
        signals.push(format!("named_paths_reasoning:{}", shape.named_paths));
        reasoning_reason.get_or_insert_with(|| {
            format!(
                "many named paths ({} >= {NAMED_PATHS_REASONING})",
                shape.named_paths
            )
        });
    } else if shape.named_paths >= NAMED_PATHS_EXECUTOR {
        signals.push(format!("named_paths_executor:{}", shape.named_paths));
        executor_floor_reason.get_or_insert_with(|| {
            format!(
                "multiple named paths ({} >= {NAMED_PATHS_EXECUTOR})",
                shape.named_paths
            )
        });
    }

    if effective_tools >= TOOLS_REASONING {
        signals.push(format!("tools_reasoning:{effective_tools}"));
        reasoning_reason.get_or_insert_with(|| {
            format!("broad tool mix ({effective_tools} >= {TOOLS_REASONING})")
        });
    } else if effective_tools >= TOOLS_EXECUTOR {
        signals.push(format!("tools_executor:{effective_tools}"));
        executor_floor_reason.get_or_insert_with(|| {
            format!("multi-tool task ({effective_tools} >= {TOOLS_EXECUTOR})")
        });
    }

    if shape.plan_present {
        signals.push("plan_present".to_string());
        executor_floor_reason.get_or_insert_with(|| "plan present: multi-step execution".into());
    }

    if trimmed.is_empty() {
        signals.push("empty_input".to_string());
        if let Some(reason) = reasoning_reason {
            return DetailedClassification {
                tier: Tier::Reasoning,
                floor: false,
                reason,
                signals,
            };
        }
        return DetailedClassification {
            tier: Tier::Executor,
            floor: false,
            reason: executor_floor_reason
                .unwrap_or_else(|| "empty task: defaulting to executor".into()),
            signals,
        };
    }

    // 3. Long-horizon text length or Reasoning keyword cues.
    let char_count = trimmed.chars().count();
    if char_count > LONG_TASK_CHARS {
        signals.push(format!("long_task_chars:{char_count}"));
        return DetailedClassification {
            tier: Tier::Reasoning,
            floor: false,
            reason: format!("long task ({char_count} chars)"),
            signals,
        };
    }

    if let Some(c) = hit(REASONING) {
        signals.push(format!("reasoning_cue:{c}"));
        return DetailedClassification {
            tier: Tier::Reasoning,
            floor: false,
            reason: format!("reasoning cue: `{c}`"),
            signals,
        };
    }

    if let Some(reason) = reasoning_reason {
        return DetailedClassification {
            tier: Tier::Reasoning,
            floor: false,
            reason,
            signals,
        };
    }

    // 4. Mechanical cues only apply on short tasks with no structural escalation above Mechanical.
    if let Some(reason) = executor_floor_reason {
        return DetailedClassification {
            tier: Tier::Executor,
            floor: false,
            reason,
            signals,
        };
    }

    if char_count < SHORT_TASK_CHARS
        && let Some(c) = hit(MECHANICAL)
    {
        signals.push(format!("mechanical_cue:{c}"));
        return DetailedClassification {
            tier: Tier::Mechanical,
            floor: false,
            reason: format!("mechanical cue: `{c}`"),
            signals,
        };
    }

    signals.push("default_executor".to_string());
    DetailedClassification {
        tier: Tier::Executor,
        floor: false,
        reason: "no strong cue: executor".into(),
        signals,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Tier::*;

    #[derive(Deserialize)]
    struct LabeledCase {
        prompt: String,
        #[serde(default)]
        shape: TaskShape,
        expected: Tier,
        #[serde(default)]
        expected_floor: Option<bool>,
    }

    #[test]
    fn routing_classify_labeled_set_accuracy() {
        let raw = include_str!("../tests/fixtures/routing_classify_set.json");
        let cases: Vec<LabeledCase> = serde_json::from_str(raw).expect("valid labeled fixture");
        assert!(
            cases.len() >= 30,
            "labeled set must have at least 30 prompts, got {}",
            cases.len()
        );

        let mut misses = Vec::new();
        for (idx, case) in cases.iter().enumerate() {
            let got = classify_with_shape(&case.prompt, &case.shape);
            let floor_ok = case.expected_floor.is_none_or(|want| got.floor == want);
            if got.tier != case.expected || !floor_ok {
                misses.push((idx, case.prompt.clone(), case.expected, got));
            }
        }

        let correct = cases.len() - misses.len();
        let accuracy = correct as f64 / cases.len() as f64;
        println!(
            "routing_classify accuracy: {:.2}% ({correct}/{})",
            accuracy * 100.0,
            cases.len()
        );
        assert!(
            accuracy >= 0.90,
            "accuracy {:.2}% below 90%, misses: {misses:?}",
            accuracy * 100.0
        );
    }

    #[test]
    fn routing_classify_blast_radius_escalation() {
        let low = classify_with_shape(
            "Rename foo to bar",
            &TaskShape {
                named_paths: 1,
                blast_radius: Some(2),
                ..TaskShape::default()
            },
        );
        assert_eq!(low.tier, Mechanical);

        let mid = classify_with_shape(
            "Rename foo to bar",
            &TaskShape {
                named_paths: 1,
                blast_radius: Some(BLAST_RADIUS_EXECUTOR),
                ..TaskShape::default()
            },
        );
        assert_eq!(mid.tier, Executor);
        assert!(
            mid.signals
                .iter()
                .any(|s| s.starts_with("blast_radius_executor:"))
        );

        let high = classify_with_shape(
            "Rename foo to bar",
            &TaskShape {
                named_paths: 1,
                blast_radius: Some(BLAST_RADIUS_REASONING),
                ..TaskShape::default()
            },
        );
        assert_eq!(high.tier, Reasoning);
        assert!(!high.floor);
        assert!(
            high.signals
                .iter()
                .any(|s| s.starts_with("blast_radius_reasoning:"))
        );
    }

    #[test]
    fn routing_classify_guardrail_floors() {
        for prompt in [
            "Fix a typo in the security policy",
            "Format the encryption module",
            "Reword the safety warning in README",
            "Review PR 412 for style",
            "Remove unused helper in authentication.rs",
        ] {
            let got = classify_text(prompt);
            assert_eq!(got.tier, Reasoning, "prompt `{prompt}` must hit Reasoning");
            assert!(got.floor, "prompt `{prompt}` must set floor=true");
            assert!(
                got.signals
                    .iter()
                    .any(|s| s.starts_with("guardrail_floor:"))
            );
        }
    }

    #[test]
    fn routing_classify_empty_input() {
        let empty = classify_text("");
        assert_eq!(empty.tier, Executor);
        assert!(!empty.floor);
        assert!(empty.signals.contains(&"empty_input".to_string()));

        let whitespace = classify_text("   \n\t  ");
        assert_eq!(whitespace.tier, Executor);
        assert!(!whitespace.floor);
        assert!(whitespace.signals.contains(&"empty_input".to_string()));
    }

    #[test]
    fn routing_classify_shape_escalations() {
        let many_paths = classify_with_shape(
            "Update comment style",
            &TaskShape {
                named_paths: NAMED_PATHS_REASONING,
                ..TaskShape::default()
            },
        );
        assert_eq!(many_paths.tier, Reasoning);

        let large_ctx = classify_with_shape(
            "Fix typo",
            &TaskShape {
                context_tokens: CONTEXT_TOKENS_REASONING,
                ..TaskShape::default()
            },
        );
        assert_eq!(large_ctx.tier, Reasoning);

        let with_plan = classify_with_shape(
            "Update labels",
            &TaskShape {
                plan_present: true,
                ..TaskShape::default()
            },
        );
        assert_eq!(with_plan.tier, Executor);

        let broad_tools = classify_with_shape(
            "Format files",
            &TaskShape {
                tool_mix: vec![
                    "read".into(),
                    "grep".into(),
                    "edit".into(),
                    "cargo_test".into(),
                    "git".into(),
                ],
                ..TaskShape::default()
            },
        );
        assert_eq!(broad_tools.tier, Reasoning);
    }

    #[test]
    fn routing_classify_hyphenated_floor_tokens_and_char_count() {
        for task in [
            "Fix typo in code-review",
            "Fix typo in security-policy",
            "Update pre-auth-hook comment",
            "git force-push branch",
        ] {
            let res = classify_text(task);
            assert_eq!(res.tier, Reasoning, "task={task:?} res={res:?}");
            assert!(res.floor, "expected floor for task={task:?} res={res:?}");
        }

        // Multibyte UTF-8: 170 chars (< SHORT_TASK_CHARS=300) but > 300 UTF-8 bytes.
        let short_utf8 = format!("fix typo: {}", "é".repeat(160));
        assert!(short_utf8.len() > SHORT_TASK_CHARS);
        assert!(short_utf8.trim().chars().count() < SHORT_TASK_CHARS);
        let short_res = classify_text(&short_utf8);
        assert_eq!(short_res.tier, Mechanical, "short_res={short_res:?}");

        // Multibyte UTF-8: 800 chars (<= LONG_TASK_CHARS=1500) but 1600 UTF-8 bytes (> 1500).
        let medium_utf8 = "é".repeat(800);
        assert!(medium_utf8.len() > LONG_TASK_CHARS);
        assert!(medium_utf8.trim().chars().count() <= LONG_TASK_CHARS);
        let medium_res = classify_text(&medium_utf8);
        assert_eq!(medium_res.tier, Executor, "medium_res={medium_res:?}");
    }
}
