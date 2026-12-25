//! Decision and outcome records of `routing.jsonl`, and how an outcome's status is derived.
use super::{Source, Tier};
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

/// One shadow-routing decision row in `routing.jsonl` (#266).
/// Never stores raw task text; only `task_sha256` and `task_len`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecisionRecord {
    pub kind: String,
    pub decision_id: String,
    pub ts_ms: u64,
    pub session: Option<String>,
    pub client: Option<String>,
    pub task_sha256: String,
    pub task_len: usize,
    pub provider: Option<String>,
    pub provider_source: Option<Source>,
    pub tier: Tier,
    pub floor: bool,
    pub advisory: bool,
    pub chosen_model: Option<String>,
    pub used_model: Option<String>,
    pub seat: Option<String>,
    pub reason: String,
    pub shadow: bool,
    /// Advisory Layer 2 recommendation when estimator shadow mode is enabled (#268); never changes the active pick.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_switch_to: Option<String>,
    /// Rationale for [`Self::would_switch_to`] when set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub would_switch_reason: Option<String>,
}

pub fn new_decision_id() -> Result<String> {
    crate::state::random_hex(8)
}

/// Trust-ordered signal explaining how an outcome's `resolved` status was determined (#267).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResolvedSignal {
    TestsGreen,
    BuildGreen,
    NoReprompt,
    NoEscalation,
    TestsFailed,
    BuildFailed,
    Escalated,
    Reprompted,
}

/// Confidence level of an outcome signal (#267).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Confidence {
    High,
    Low,
}

/// Inputs used to derive [`OutcomeSignal`] in trust order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SignalInputs {
    pub tests_passed: Option<bool>,
    pub build_passed: Option<bool>,
    pub user_reprompted: Option<bool>,
    pub escalated: bool,
}

/// Resolved status and its provenance signal/confidence.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutcomeSignal {
    pub resolved: bool,
    pub signal: ResolvedSignal,
    pub confidence: Confidence,
    pub low_confidence: bool,
}

/// Derive [`OutcomeSignal`] in trust order: tests > build > escalation/reprompt.
/// Classes without a test or build signal are always marked low confidence.
#[must_use]
pub fn resolve_outcome(inputs: &SignalInputs) -> OutcomeSignal {
    if let Some(passed) = inputs.tests_passed {
        return OutcomeSignal {
            resolved: passed,
            signal: if passed {
                ResolvedSignal::TestsGreen
            } else {
                ResolvedSignal::TestsFailed
            },
            confidence: Confidence::High,
            low_confidence: false,
        };
    }
    if let Some(passed) = inputs.build_passed {
        return OutcomeSignal {
            resolved: passed,
            signal: if passed {
                ResolvedSignal::BuildGreen
            } else {
                ResolvedSignal::BuildFailed
            },
            confidence: Confidence::High,
            low_confidence: false,
        };
    }
    let (resolved, signal) = if inputs.escalated {
        (false, ResolvedSignal::Escalated)
    } else if inputs.user_reprompted == Some(true) {
        (false, ResolvedSignal::Reprompted)
    } else if inputs.user_reprompted == Some(false) {
        (true, ResolvedSignal::NoReprompt)
    } else {
        (true, ResolvedSignal::NoEscalation)
    };
    OutcomeSignal {
        resolved,
        signal,
        confidence: Confidence::Low,
        low_confidence: true,
    }
}

/// Billed cost and token usage reported by the host/provider. Never estimated or synthesized.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct BilledCost {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cost_usd: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_input_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cache_read_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub billed_cache_write_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_burn: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub quota_unit: Option<String>,
}

impl BilledCost {
    /// Validate billed cost and quota fields without synthesizing or estimating values.
    pub fn validate(&self) -> Result<()> {
        if let Some(c) = self.billed_cost_usd {
            ensure!(
                c.is_finite() && c >= 0.0,
                "billed_cost_usd must be finite and non-negative"
            );
        }
        if let Some(q) = self.quota_burn {
            ensure!(
                q.is_finite() && q >= 0.0,
                "quota_burn must be finite and non-negative"
            );
        }
        if let Some(unit) = self.quota_unit.as_deref() {
            let trimmed = unit.trim();
            ensure!(
                !trimmed.is_empty() && trimmed.chars().count() <= 64,
                "quota_unit must be non-empty and at most 64 characters"
            );
        }
        Ok(())
    }
}

/// Outcome log record linked to a [`DecisionRecord`] by `decision_id` (#267).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct OutcomeRecord {
    pub kind: String,
    pub decision_id: String,
    pub ts_ms: u64,
    pub model_used: Option<String>,
    pub task_class: Option<String>,
    pub turns: u32,
    pub retries: u32,
    pub escalations: u32,
    pub escalated_to: Option<String>,
    pub billed: BilledCost,
    pub cost_source: String,
    pub resolved: bool,
    pub signal: ResolvedSignal,
    pub confidence: Confidence,
    pub low_confidence: bool,
}
