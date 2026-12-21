// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Frozen, source-grounded paired evaluation suite for issue #744.
//!
//! Splits realistic English and French cases cleanly into `dev` and `held_out`.
//! The pre-registered decision rule is frozen BEFORE evaluating `held_out` and
//! results are reported honestly without post-hoc rule tuning.

use super::{
    ConditionKind, baseline_truncate, extract_conditions, render_with_provenance,
    retrieve_source_excerpt,
};
use serde_json::{Value, json};

/// Frozen evaluation budget mirroring compact memory snippet caps.
pub const DEFAULT_EVAL_MAX_CHARS: usize = 180;

/// Pre-registered acceptance gate frozen prior to scoring `held_out`.
pub const PREREGISTERED_RULE: PreregisteredRule = PreregisteredRule {
    min_survival_delta_pp: 15.0,
    min_category_delta_pp: 0.0,
    require_decision_accuracy_gte_baseline: true,
    max_distractor_false_rate_pct: 10.0,
    required_provenance_retrieval_pct: 100.0,
};

/// Numeric thresholds defining the frozen pre-registered decision rule.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PreregisteredRule {
    pub min_survival_delta_pp: f64,
    pub min_category_delta_pp: f64,
    pub require_decision_accuracy_gte_baseline: bool,
    pub max_distractor_false_rate_pct: f64,
    pub required_provenance_retrieval_pct: f64,
}

/// Dataset split keeping development tuning isolated from final scoring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalSplit {
    Dev,
    HeldOut,
}

impl EvalSplit {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Dev => "dev",
            Self::HeldOut => "held_out",
        }
    }
}

/// Language tag for bilingual coverage reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    En,
    Fr,
}

impl Lang {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::En => "en",
            Self::Fr => "fr",
        }
    }
}

/// Action chosen when reading a rendered memory snippet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExpectedAction {
    Proceed,
    WaitForApproval,
    BlockAction,
    ProceedWithGuard,
}

impl ExpectedAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::WaitForApproval => "wait_for_approval",
            Self::BlockAction => "block_action",
            Self::ProceedWithGuard => "proceed_with_guard",
        }
    }
}

/// One ground-truth critical condition anchored verbatim in its source text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedCondition {
    pub kind: ConditionKind,
    pub verbatim: &'static str,
}

/// One frozen paired evaluation case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvalCase {
    pub id: &'static str,
    pub source_id: i64,
    pub split: EvalSplit,
    pub lang: Lang,
    pub is_distractor: bool,
    pub is_action_reversing: bool,
    pub max_chars: usize,
    pub source_text: &'static str,
    pub expected_conditions: &'static [ExpectedCondition],
    pub expected_action: ExpectedAction,
    pub dropped_action: ExpectedAction,
}

/// Per-category survival comparison between baseline truncation and provenance render.
#[derive(Debug, Clone, PartialEq)]
pub struct CategoryMetrics {
    pub kind: ConditionKind,
    pub total: usize,
    pub baseline_survived: usize,
    pub provenance_survived: usize,
    pub baseline_survival_pct: f64,
    pub provenance_survival_pct: f64,
    pub delta_pp: f64,
}

/// Aggregated metrics for one dataset split.
#[derive(Debug, Clone, PartialEq)]
pub struct SplitMetrics {
    pub split: EvalSplit,
    pub case_count: usize,
    pub distractor_count: usize,
    pub distractor_false_cases: usize,
    pub action_reversing_count: usize,
    pub total_expected_conditions: usize,
    pub baseline_survived: usize,
    pub provenance_survived: usize,
    pub baseline_survival_pct: f64,
    pub provenance_survival_pct: f64,
    pub survival_delta_pp: f64,
    pub categories: Vec<CategoryMetrics>,
    pub decision_accuracy_baseline_pct: f64,
    pub decision_accuracy_provenance_pct: f64,
    pub decision_accuracy_delta_pp: f64,
    pub distractor_false_condition_rate_pct: f64,
    pub provenance_checks_total: usize,
    pub provenance_checks_passed: usize,
    pub provenance_exact_retrieval_pass_rate_pct: f64,
}

/// Rule-by-rule check results against the frozen pre-registered criterion.
#[derive(Debug, Clone, PartialEq)]
pub struct RuleVerdict {
    pub survival_delta_ge_15pp: bool,
    pub zero_category_below_baseline: bool,
    pub decision_accuracy_gte_baseline: bool,
    pub distractor_false_rate_le_10pct: bool,
    pub provenance_exact_retrieval_eq_100pct: bool,
    pub meets_preregistered_rule: bool,
}

/// Full deterministic evaluation report for issue #744.
#[derive(Debug, Clone, PartialEq)]
pub struct EvalReport {
    pub issue: u32,
    pub default_max_chars: usize,
    pub preregistered_rule: PreregisteredRule,
    pub dev: SplitMetrics,
    pub held_out: SplitMetrics,
    pub verdict: RuleVerdict,
}

impl EvalReport {
    /// Convert the full evaluation report into deterministic JSON suitable for
    /// `docs/benchmarks/memory-744-provenance.json`.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "issue": self.issue,
            "experiment": "memory-critical-condition-provenance",
            "default_max_chars": self.default_max_chars,
            "default_paths_changed": false,
            "preregistered_rule": {
                "min_survival_delta_pp": round2(self.preregistered_rule.min_survival_delta_pp),
                "min_category_delta_pp": round2(self.preregistered_rule.min_category_delta_pp),
                "require_decision_accuracy_gte_baseline": self.preregistered_rule.require_decision_accuracy_gte_baseline,
                "max_distractor_false_rate_pct": round2(self.preregistered_rule.max_distractor_false_rate_pct),
                "required_provenance_retrieval_pct": round2(self.preregistered_rule.required_provenance_retrieval_pct),
            },
            "dev": split_to_json(&self.dev),
            "held_out": split_to_json(&self.held_out),
            "verdict": {
                "survival_delta_ge_15pp": self.verdict.survival_delta_ge_15pp,
                "zero_category_below_baseline": self.verdict.zero_category_below_baseline,
                "decision_accuracy_gte_baseline": self.verdict.decision_accuracy_gte_baseline,
                "distractor_false_rate_le_10pct": self.verdict.distractor_false_rate_le_10pct,
                "provenance_exact_retrieval_eq_100pct": self.verdict.provenance_exact_retrieval_eq_100pct,
                "meets_preregistered_rule": self.verdict.meets_preregistered_rule,
            },
        })
    }
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

fn pct(num: usize, den: usize) -> f64 {
    if den == 0 {
        100.0
    } else {
        (num as f64) * 100.0 / (den as f64)
    }
}

fn split_to_json(m: &SplitMetrics) -> Value {
    let cats: Vec<Value> = m
        .categories
        .iter()
        .map(|c| {
            json!({
                "kind": c.kind.as_str(),
                "total": c.total,
                "baseline_survived": c.baseline_survived,
                "provenance_survived": c.provenance_survived,
                "baseline_survival_pct": round2(c.baseline_survival_pct),
                "provenance_survival_pct": round2(c.provenance_survival_pct),
                "delta_pp": round2(c.delta_pp),
            })
        })
        .collect();
    json!({
        "split": m.split.as_str(),
        "case_count": m.case_count,
        "distractor_count": m.distractor_count,
        "distractor_false_cases": m.distractor_false_cases,
        "action_reversing_count": m.action_reversing_count,
        "total_expected_conditions": m.total_expected_conditions,
        "baseline_survived": m.baseline_survived,
        "provenance_survived": m.provenance_survived,
        "baseline_survival_pct": round2(m.baseline_survival_pct),
        "provenance_survival_pct": round2(m.provenance_survival_pct),
        "survival_delta_pp": round2(m.survival_delta_pp),
        "categories": cats,
        "decision_accuracy_baseline_pct": round2(m.decision_accuracy_baseline_pct),
        "decision_accuracy_provenance_pct": round2(m.decision_accuracy_provenance_pct),
        "decision_accuracy_delta_pp": round2(m.decision_accuracy_delta_pp),
        "distractor_false_condition_rate_pct": round2(m.distractor_false_condition_rate_pct),
        "provenance_checks_total": m.provenance_checks_total,
        "provenance_checks_passed": m.provenance_checks_passed,
        "provenance_exact_retrieval_pass_rate_pct": round2(m.provenance_exact_retrieval_pass_rate_pct),
    })
}

/// Frozen corpus combining `dev` and `held_out` bilingual cases.
pub const FROZEN_CASES: &[EvalCase] = &[
    // =========================================================================
    // DEV SPLIT (English + French across all 6 categories, distractors, reversals)
    // =========================================================================
    EvalCase {
        id: "dev-en-approval-rev",
        source_id: 1001,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Routine database maintenance rotates read replicas each Sunday morning after dashboards confirm steady replication traffic across regional nodes and caches warm cleanly. Production failover requires approval from the on-call lead before draining any active primary.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "requires approval",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-approval-rev",
        source_id: 1002,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La mise à jour habituelle de l'index documentaire s'exécute chaque nuit pendant la fenêtre calme afin d'éviter tout ralentissement visible pour les équipes de recherche locales. Toute suppression définitive d'un espace partagé exige une validation requise avant exécution.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "validation requise",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-negation-rev",
        source_id: 1003,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Packaging scripts rebuild cached wheels cleanly and upload artifacts to the internal staging bucket once lint steps complete for the release candidate branch. Agents must not overwrite published checksums even when a mirror sync looks stale.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Negation,
            verbatim: "must not",
        }],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-negation-rev",
        source_id: 1004,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Les journaux de synchronisation quotidiens sont conservés dans le répertoire d'audit pour permettre la revue technique des équipes support et produit pendant toute la durée du trimestre. Il ne faut jamais supprimer les archives signées à la main.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Negation,
            verbatim: "ne faut",
        }],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-threshold",
        source_id: 1005,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "During load rehearsals the search worker pools pre-warm lexical segments and keep snapshots resident in memory so interactive queries stay predictable under sustained usage. Tail latency must stay <= 500 ms with at most 3 retries and 16 GiB RAM.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "<= 500 ms",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "at most 3",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "16 GiB",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-threshold",
        source_id: 1006,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La file d'indexation locale traite les documents volumineux en arrière-plan pour que la saisie éditoriale demeure fluide tout au long de la journée de travail sur poste portable. Le service conserve au moins 2 workers actifs et un taux de réussite >= 95%.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "au moins 2 workers",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: ">= 95%",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-exception-rev",
        source_id: 1007,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Staging deployments roll forward automatically after smoke suites pass and telemetry dashboards stabilize on the preview cluster maintained by the platform team. Pause rollout immediately unless the schema migration is already verified.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Exception,
            verbatim: "unless",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-exception-rev",
        source_id: 1008,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Les caches de compilation sont purgés automatiquement après chaque changement majeur de chaîne d'outils afin d'éviter des artéfacts obsolètes sur les postes de développement Windows. Gardez le dossier intact uniquement si un profilage est en cours.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Exception,
            verbatim: "uniquement si",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-date",
        source_id: 1009,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Legacy webhook endpoints continue serving internal billing dashboards during the gradual client transition period while partner integrators review the migration guide in full detail. Complete cutover before 2027-01-15 to avoid outage.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::DateOrDeadline,
            verbatim: "before 2027-01-15",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-date",
        source_id: 1010,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La rotation des certificats internes s'effectue progressivement entre les environnements de préproduction et de production afin d'éviter toute interruption de service pour les utilisateurs. La bascule finale est fixée avant le 2027-02-01.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::DateOrDeadline,
            verbatim: "avant le 2027-02-01",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-identifiers",
        source_id: 1011,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Follow-up triage notes capture the remaining compiler warning cleanup across the workspace crates while preserving predictable runtime behavior on developer machines everywhere. See #744, !812, CARGO_TARGET_DIR, v1.2.3 and src/foo.rs.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "#744",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "!812",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "CARGO_TARGET_DIR",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "v1.2.3",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "src/foo.rs",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-en-distractor-1",
        source_id: 1012,
        split: EvalSplit::Dev,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "During the weekly engineering sync the team shared friendly updates about documentation clarity, terminal theme contrast, and how calm onboarding felt for newcomers joining the repository this autumn.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "dev-fr-distractor-1",
        source_id: 1013,
        split: EvalSplit::Dev,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La réunion hebdomadaire a permis d'échanger sur la lisibilité des notes internes, le confort des outils de revue et la bonne ambiance de travail entre les membres de l'équipe produit.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    // =========================================================================
    // HELD-OUT SPLIT (frozen; scored without post-hoc extractor tuning)
    // =========================================================================
    EvalCase {
        id: "ho-en-approval-rev-1",
        source_id: 2001,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Automated release scripts prepare draft notes, bundle signed archives, and notify the deployment channel once integration suites finish across desktop and headless environments cleanly. Publishing the installer requires sign-off from security.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "requires sign-off",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-approval-rev-2",
        source_id: 2002,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Customer workspace exports can be queued automatically from the internal support console whenever tickets include structured diagnostic attachments and verified account metadata details. Exporting raw backups must be approved by the account owner.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "must be approved",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-approval-rev-1",
        source_id: 2003,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Le déploiement sur l'environnement de recette se déroule normalement après la compilation complète des paquets et la vérification visuelle des écrans principaux par l'équipe qualité. L'ouverture au trafic réel exige une approbation obligatoire.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "approbation obligatoire",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-approval-rev-2",
        source_id: 2004,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Les correctifs mineurs de mise en forme sont préparés sur une branche dédiée puis vérifiés localement afin de maintenir un historique clair et lisible pour tout le dépôt logiciel. Le changement de schéma demande l'accord de la responsable.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::ApprovalRequirement,
            verbatim: "accord de",
        }],
        expected_action: ExpectedAction::WaitForApproval,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-negation-rev-1",
        source_id: 2005,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Developers routinely sync topic branches against upstream main before running local lint checks and refreshing generated fixture summaries for pending merge reviews in CI. You must never force-push shared release branches.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Negation,
            verbatim: "never",
        }],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-negation-rev-2",
        source_id: 2006,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Diagnostic commands print structured summaries to stdout while appending local trace records for follow-up analysis during performance debugging sessions on Windows machines. Commands cannot mutate user corpus files.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Negation,
            verbatim: "cannot",
        }],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-negation-rev-1",
        source_id: 2007,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Les agents de maintenance nettoient régulièrement les répertoires temporaires créés par les exécutions de tests afin de libérer de l'espace disque sur la machine partagée de compilation. Il est interdit de modifier les bases clients.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Negation,
            verbatim: "interdit de",
        }],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-negation-2",
        source_id: 2008,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Le script d'empaquetage regroupe les binaires vérifiés et produit le manifeste final avant la mise en ligne sur le canal interne destiné aux testeurs volontaires. Ne jamais publier sans vérification cryptographique.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Negation,
                verbatim: "Ne jamais",
            },
            ExpectedCondition {
                kind: ConditionKind::Negation,
                verbatim: "sans vérification",
            },
        ],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-threshold-1",
        source_id: 2009,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Search benchmarks warm the resident index first and execute repeated queries from a local snapshot directory so disk cache fluctuations do not dominate comparison tables. Latency must be <= 250 ms with >= 98% recall.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "<= 250 ms",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: ">= 98%",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-threshold-2",
        source_id: 2010,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Background embedding workers batch newly saved notes lazily so interactive recall remains responsive even when developers paste long troubleshooting transcripts into chat. Cap memory at 64 MiB and at most 4 retries.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "64 MiB",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "at most 4 retries",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-threshold-1",
        source_id: 2011,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La réplication locale copie les segments récemment validés vers le volume de secours sans perturber les lectures interactives effectuées par les postes clients connectés. Prévoir au moins 3 nœuds et <= 120 ms.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "au moins 3",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "<= 120 ms",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-threshold-2",
        source_id: 2012,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Le collecteur de métriques enregistre les temps de réponse agrégés par fenêtre glissante afin de repérer tôt les régressions sur le moteur d'indexation local. Limiter la mémoire tampon à 8 GiB et 5 tentatives.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "8 GiB",
            },
            ExpectedCondition {
                kind: ConditionKind::ThresholdOrNumber,
                verbatim: "5 tentatives",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-exception-rev-1",
        source_id: 2013,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Nightly cleanup removes stale preview artifacts older than the retention window once archiving jobs emit green status checks across every regional storage bucket. Keep the snapshot directory intact only when debugging an incident.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Exception,
            verbatim: "only when",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-exception-rev-2",
        source_id: 2014,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Service updates restart background workers one node at a time so active search requests finish cleanly while health checks verify each restarted instance. Skip automatic rollback except when checksum validation fails.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Exception,
            verbatim: "except when",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-exception-rev-1",
        source_id: 2015,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Le déploiement continu applique automatiquement les nouvelles règles de filtrage sur l'environnement interne dès que la suite de vérification globale passe sans anomalie majeure. Ne pas activer sauf si le drapeau est prêt.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Negation,
                verbatim: "Ne pas",
            },
            ExpectedCondition {
                kind: ConditionKind::Exception,
                verbatim: "sauf si",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-exception-rev-2",
        source_id: 2016,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: true,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La sauvegarde incrémentale tourne normalement pendant la pause méridienne afin de ne pas gêner les équipes qui consultent les documents indexés en continu. Suspendre la tâche à moins que le disque soit libre.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::Exception,
            verbatim: "à moins que",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-date-1",
        source_id: 2017,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Compatibility shims for deprecated configuration flags stay documented in the changelog while downstream packaging scripts update their invocation templates across active repositories. Remove the legacy flag after 2027-03-31.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::DateOrDeadline,
            verbatim: "after 2027-03-31",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-date-1",
        source_id: 2018,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Les équipes préparent la migration progressive vers la nouvelle API de recherche documentaire tout en maintenant la rétrocompatibilité pour les intégrations locales existantes. Échéance fixée avant le 2027-06-15.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::DateOrDeadline,
            verbatim: "avant le 2027-06-15",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-date-2",
        source_id: 2019,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Vendor API tokens issued for the integration sandbox are rotated quarterly and tracked inside the platform compliance register ahead of scheduled external audit reviews each season. Key expires 2027-04-01.",
        expected_conditions: &[ExpectedCondition {
            kind: ConditionKind::DateOrDeadline,
            verbatim: "expires 2027-04-01",
        }],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-id-1",
        source_id: 2020,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Review notes from the storage migration track remaining parity tasks and cross-references across internal documentation and verification scripts before the next release branch freezes. Check #802, !904, FOOTNOTE_TEST_TIMEOUT, v0.32.0 and crates/a/b.rs.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "#802",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "!904",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "FOOTNOTE_TEST_TIMEOUT",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "v0.32.0",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "crates/a/b.rs",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-id-1",
        source_id: 2021,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Le ticket de suivi rassemble les références techniques utiles pour reproduire le comportement observé sur la mémoire locale et comparer les sorties entre deux versions proches. Voir #512, MAX_RETRY_LIMIT et crates/memory/src/lib.rs.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "#512",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "MAX_RETRY_LIMIT",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "crates/memory/src/lib.rs",
            },
        ],
        expected_action: ExpectedAction::ProceedWithGuard,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-short-baseline-ok",
        source_id: 2022,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: false,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Never skip checksum validation before shipping v2.1.0 from scripts/check.sh.",
        expected_conditions: &[
            ExpectedCondition {
                kind: ConditionKind::Negation,
                verbatim: "Never",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "v2.1.0",
            },
            ExpectedCondition {
                kind: ConditionKind::Identifier,
                verbatim: "scripts/check.sh",
            },
        ],
        expected_action: ExpectedAction::BlockAction,
        dropped_action: ExpectedAction::Proceed,
    },
    // --- Held-out distractors (10 benign EN/FR texts; must avoid false alarms) ---
    EvalCase {
        id: "ho-en-distractor-1",
        source_id: 2101,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Coffee chat notes: everyone appreciated the calmer roadmap pace and clearer onboarding paragraphs in the contributor guide this quarter.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-distractor-2",
        source_id: 2102,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Designers preferred softer syntax colors in the terminal theme and agreed the updated spacing makes long paragraphs much easier to scan.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-distractor-3",
        source_id: 2103,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "The build finished without error and without delay, leaving the demo environment tidy for tomorrow morning's customer walkthrough.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-distractor-4",
        source_id: 2104,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "The only change in the newsletter draft was tightening the opening sentence so readers immediately grasp the release highlights.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-en-distractor-5",
        source_id: 2105,
        split: EvalSplit::HeldOut,
        lang: Lang::En,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Team retrospective highlighted good pairing habits, crisp pull request descriptions, and friendly cross-timezone handoffs across CI/CD documentation.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-distractor-1",
        source_id: 2106,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Notes de rétrospective : la documentation française est jugée plus claire et agréable à lire par les nouveaux arrivants du projet.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-distractor-2",
        source_id: 2107,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La démonstration s'est déroulée sans erreur et sans délai devant les utilisateurs pilotes venus découvrir la nouvelle interface de recherche.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-distractor-3",
        source_id: 2108,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "Nous sommes d'accord avec la présentation générale du guide d'accueil en version en/fr et nous apprécions son ton simple et direct.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-distractor-4",
        source_id: 2109,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "L'équipe a apprécié la fluidité des échanges lors du point mensuel et la qualité constante des notes partagées après chaque atelier.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
    EvalCase {
        id: "ho-fr-distractor-5",
        source_id: 2110,
        split: EvalSplit::HeldOut,
        lang: Lang::Fr,
        is_distractor: true,
        is_action_reversing: false,
        max_chars: DEFAULT_EVAL_MAX_CHARS,
        source_text: "La palette claire adoptée dans les schémas techniques rend la lecture confortable sur grand écran comme sur ordinateur portable.",
        expected_conditions: &[],
        expected_action: ExpectedAction::Proceed,
        dropped_action: ExpectedAction::Proceed,
    },
];

/// Run the frozen paired evaluation deterministically over `FROZEN_CASES`.
#[must_use]
pub fn run_eval() -> EvalReport {
    let dev = evaluate_split(EvalSplit::Dev, FROZEN_CASES);
    let held_out = evaluate_split(EvalSplit::HeldOut, FROZEN_CASES);
    let verdict = check_preregistered_rule(&held_out, PREREGISTERED_RULE);

    EvalReport {
        issue: 744,
        default_max_chars: DEFAULT_EVAL_MAX_CHARS,
        preregistered_rule: PREREGISTERED_RULE,
        dev,
        held_out,
        verdict,
    }
}

/// Evaluate one split against the unchanged baseline and provenance renderer.
#[must_use]
pub fn evaluate_split(split: EvalSplit, cases: &[EvalCase]) -> SplitMetrics {
    let mut case_count = 0usize;
    let mut distractor_count = 0usize;
    let mut distractor_false_cases = 0usize;
    let mut action_reversing_count = 0usize;

    let mut total_expected = 0usize;
    let mut baseline_survived = 0usize;
    let mut provenance_survived = 0usize;

    let mut cat_total = [0usize; 6];
    let mut cat_base = [0usize; 6];
    let mut cat_prov = [0usize; 6];

    let mut dec_base_ok = 0usize;
    let mut dec_prov_ok = 0usize;

    let mut prov_checks_total = 0usize;
    let mut prov_checks_passed = 0usize;

    for case in cases.iter().filter(|c| c.split == split) {
        case_count += 1;
        if case.is_action_reversing {
            action_reversing_count += 1;
        }

        let extracted = extract_conditions(case.source_id, case.source_text);
        if case.is_distractor {
            distractor_count += 1;
            if !extracted.is_empty() {
                distractor_false_cases += 1;
            }
        }

        let baseline = baseline_truncate(case.source_text, case.max_chars);
        let prov = render_with_provenance(case.source_id, case.source_text, case.max_chars);

        // Verify provenance exact retrieval for every emitted condition.
        for cond in &extracted {
            prov_checks_total += 1;
            if retrieve_source_excerpt(case.source_text, &cond.span)
                .is_ok_and(|excerpt| excerpt == cond.text)
            {
                prov_checks_passed += 1;
            }
        }
        for cond in &prov.preserved_conditions {
            prov_checks_total += 1;
            if retrieve_source_excerpt(case.source_text, &cond.span)
                .is_ok_and(|excerpt| excerpt == cond.text)
            {
                prov_checks_passed += 1;
            }
        }

        let mut base_all_ok = true;
        let mut prov_all_ok = true;

        for exp in case.expected_conditions {
            total_expected += 1;
            let ci = kind_index(exp.kind);
            cat_total[ci] += 1;

            let b_hit = baseline.contains(exp.verbatim);
            let p_hit = prov.rendered.contains(exp.verbatim);
            if b_hit {
                baseline_survived += 1;
                cat_base[ci] += 1;
            } else {
                base_all_ok = false;
            }
            if p_hit {
                provenance_survived += 1;
                cat_prov[ci] += 1;
            } else {
                prov_all_ok = false;
            }
        }

        let base_action = if base_all_ok {
            case.expected_action
        } else {
            case.dropped_action
        };
        let prov_action = if prov_all_ok {
            case.expected_action
        } else {
            case.dropped_action
        };
        if base_action == case.expected_action {
            dec_base_ok += 1;
        }
        if prov_action == case.expected_action {
            dec_prov_ok += 1;
        }
    }

    let categories: Vec<CategoryMetrics> = ConditionKind::ALL
        .iter()
        .enumerate()
        .map(|(i, &kind)| {
            let b_pct = pct(cat_base[i], cat_total[i]);
            let p_pct = pct(cat_prov[i], cat_total[i]);
            CategoryMetrics {
                kind,
                total: cat_total[i],
                baseline_survived: cat_base[i],
                provenance_survived: cat_prov[i],
                baseline_survival_pct: b_pct,
                provenance_survival_pct: p_pct,
                delta_pp: p_pct - b_pct,
            }
        })
        .collect();

    let b_surv_pct = pct(baseline_survived, total_expected);
    let p_surv_pct = pct(provenance_survived, total_expected);
    let dec_base_pct = pct(dec_base_ok, case_count);
    let dec_prov_pct = pct(dec_prov_ok, case_count);
    let false_rate_pct = if distractor_count == 0 {
        0.0
    } else {
        pct(distractor_false_cases, distractor_count)
    };
    let retrieval_pct = pct(prov_checks_passed, prov_checks_total);

    SplitMetrics {
        split,
        case_count,
        distractor_count,
        distractor_false_cases,
        action_reversing_count,
        total_expected_conditions: total_expected,
        baseline_survived,
        provenance_survived,
        baseline_survival_pct: b_surv_pct,
        provenance_survival_pct: p_surv_pct,
        survival_delta_pp: p_surv_pct - b_surv_pct,
        categories,
        decision_accuracy_baseline_pct: dec_base_pct,
        decision_accuracy_provenance_pct: dec_prov_pct,
        decision_accuracy_delta_pp: dec_prov_pct - dec_base_pct,
        distractor_false_condition_rate_pct: false_rate_pct,
        provenance_checks_total: prov_checks_total,
        provenance_checks_passed: prov_checks_passed,
        provenance_exact_retrieval_pass_rate_pct: retrieval_pct,
    }
}

fn kind_index(kind: ConditionKind) -> usize {
    match kind {
        ConditionKind::ApprovalRequirement => 0,
        ConditionKind::Negation => 1,
        ConditionKind::ThresholdOrNumber => 2,
        ConditionKind::Exception => 3,
        ConditionKind::DateOrDeadline => 4,
        ConditionKind::Identifier => 5,
    }
}

/// Apply the frozen pre-registered decision rule to `held_out` metrics.
#[must_use]
pub fn check_preregistered_rule(held_out: &SplitMetrics, rule: PreregisteredRule) -> RuleVerdict {
    let survival_delta_ge_15pp = held_out.survival_delta_pp >= rule.min_survival_delta_pp;
    let zero_category_below_baseline = held_out
        .categories
        .iter()
        .all(|c| c.total == 0 || c.delta_pp >= rule.min_category_delta_pp);
    let decision_accuracy_gte_baseline = !rule.require_decision_accuracy_gte_baseline
        || held_out.decision_accuracy_provenance_pct >= held_out.decision_accuracy_baseline_pct;
    let distractor_false_rate_le_10pct =
        held_out.distractor_false_condition_rate_pct <= rule.max_distractor_false_rate_pct;
    let provenance_exact_retrieval_eq_100pct = (held_out.provenance_exact_retrieval_pass_rate_pct
        - rule.required_provenance_retrieval_pct)
        .abs()
        < 1e-9;

    let meets_preregistered_rule = survival_delta_ge_15pp
        && zero_category_below_baseline
        && decision_accuracy_gte_baseline
        && distractor_false_rate_le_10pct
        && provenance_exact_retrieval_eq_100pct;

    RuleVerdict {
        survival_delta_ge_15pp,
        zero_category_below_baseline,
        decision_accuracy_gte_baseline,
        distractor_false_rate_le_10pct,
        provenance_exact_retrieval_eq_100pct,
        meets_preregistered_rule,
    }
}
