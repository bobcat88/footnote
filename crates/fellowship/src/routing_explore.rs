// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Opt-in bounded exploration for Layer 2 routing (#269).
//!
//! Strictly off by default (`ExploreConfig::default().enabled == false`). When explicitly enabled
//! with a bounded exploration and optional dollar budget, only low-risk, reversible tasks with a
//! verifiable outcome signal (e.g. unit test, compiler, lint, or exit-code check) and a non-floor,
//! non-`Reasoning` tier may try a cheaper untried or under-sampled (`samples < MIN_SAMPLES`)
//! challenger from the route's ladder. Every exploration records `escalation_target` pointing to
//! the incumbent model so any failed verification can escalate cleanly.

use crate::routing_estimator::{
    Decision, Estimator, MIN_SAMPLES, SWITCH_MARGIN, norm_class, pick_with_estimator,
};
use crate::{Host, Pick, PickRequest, Tier};
use serde::{Deserialize, Serialize};

/// Default maximum number of exploratory picks when exploration is enabled.
pub const DEFAULT_MAX_EXPLORATIONS: u32 = 10;
/// Default minimum relative savings required before trying a cheaper challenger.
pub const DEFAULT_MIN_SAVINGS_RATIO: f64 = SWITCH_MARGIN;

/// Configuration for opt-in bounded exploration.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ExploreConfig {
    /// Master switch. Strictly `false` by default.
    pub enabled: bool,
    /// Hard cap on total exploratory picks allowed in [`ExploreState`].
    pub max_explorations: u32,
    /// Optional hard cap on cumulative exploration cost in USD.
    pub max_cost_usd: Option<f64>,
    /// Minimum relative cost/rung savings (`0.0..1.0`) a challenger must offer over the incumbent.
    pub min_savings_ratio: f64,
}

impl Default for ExploreConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            max_explorations: DEFAULT_MAX_EXPLORATIONS,
            max_cost_usd: None,
            min_savings_ratio: DEFAULT_MIN_SAVINGS_RATIO,
        }
    }
}

/// Per-task safety and verifiability context required before exploration is allowed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExploreTaskContext {
    pub low_risk: bool,
    pub reversible: bool,
    /// Whether the task has an objective verification signal (tests, compiler, lint, exit code).
    pub has_verifiable_signal: bool,
}

impl ExploreTaskContext {
    /// Returns `true` only when all three safety and verification gates hold.
    #[must_use]
    pub const fn is_eligible(&self) -> bool {
        self.low_risk && self.reversible && self.has_verifiable_signal
    }
}

/// Snapshot of exploration budget consumption and remaining allowance.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExploreBudget {
    pub max_explorations: u32,
    pub spent_explorations: u32,
    pub remaining_explorations: u32,
    pub max_cost_usd: Option<f64>,
    pub spent_cost_usd: f64,
    pub remaining_cost_usd: Option<f64>,
}

/// Mutable exploration budget tracker.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExploreState {
    pub explorations_spent: u32,
    pub cost_spent_usd: f64,
}

impl ExploreState {
    /// Creates a fresh zero-spent exploration state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Remaining exploratory picks under `config`.
    #[must_use]
    pub const fn remaining_explorations(&self, config: &ExploreConfig) -> u32 {
        config
            .max_explorations
            .saturating_sub(self.explorations_spent)
    }

    /// Remaining USD exploration budget under `config`, if a dollar cap is configured.
    #[must_use]
    pub fn remaining_cost_usd(&self, config: &ExploreConfig) -> Option<f64> {
        config.max_cost_usd.map(|cap| {
            if !cap.is_finite() || cap <= 0.0 {
                0.0
            } else {
                (cap - self.cost_spent_usd).max(0.0)
            }
        })
    }

    /// Current budget snapshot for `config`.
    #[must_use]
    pub fn budget(&self, config: &ExploreConfig) -> ExploreBudget {
        ExploreBudget {
            max_explorations: config.max_explorations,
            spent_explorations: self.explorations_spent,
            remaining_explorations: self.remaining_explorations(config),
            max_cost_usd: config.max_cost_usd,
            spent_cost_usd: self.cost_spent_usd,
            remaining_cost_usd: self.remaining_cost_usd(config),
        }
    }

    /// Returns `true` when `config` is enabled and both count and optional USD budgets remain.
    #[must_use]
    pub fn has_budget(&self, config: &ExploreConfig) -> bool {
        if !config.enabled || self.explorations_spent >= config.max_explorations {
            return false;
        }
        match config.max_cost_usd {
            Some(cap) => cap.is_finite() && cap > 0.0 && self.cost_spent_usd < cap,
            None => true,
        }
    }

    /// Records observed billed cost for an exploratory run. Non-finite or negative values are ignored.
    pub fn record_cost(&mut self, cost_usd: f64) {
        if cost_usd.is_finite() && cost_usd > 0.0 {
            self.cost_spent_usd += cost_usd;
        }
    }
}

/// Routing decision with bounded-exploration metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct ExploreDecision {
    pub decision: Decision,
    /// `true` when a cheaper under-sampled challenger was selected instead of the incumbent.
    pub explored: bool,
    /// Incumbent model to escalate to if the explored candidate fails verification.
    pub escalation_target: Option<String>,
}

impl ExploreDecision {
    /// Deterministic fallback model (the incumbent) when `explored` is `true`.
    #[must_use]
    pub fn fallback_model(&self) -> Option<&str> {
        self.escalation_target.as_deref()
    }
}

fn keep(decision: Decision) -> ExploreDecision {
    ExploreDecision {
        decision,
        explored: false,
        escalation_target: None,
    }
}

fn savings_ok(
    idx: usize,
    incumbent_idx: usize,
    challenger_cost: Option<f64>,
    incumbent_cost: Option<f64>,
    min_savings_ratio: f64,
) -> bool {
    if !min_savings_ratio.is_finite() || !(0.0..1.0).contains(&min_savings_ratio) {
        return false;
    }
    if let Some(i_cost) = incumbent_cost {
        if !i_cost.is_finite() || i_cost < 0.0 {
            return false;
        }
        if i_cost == 0.0 {
            return matches!(challenger_cost, Some(c) if c.is_finite() && c == 0.0)
                && min_savings_ratio == 0.0;
        }
        if let Some(c_cost) = challenger_cost {
            return c_cost.is_finite()
                && c_cost >= 0.0
                && c_cost <= i_cost * (1.0 - min_savings_ratio);
        }
    }
    // Untried challengers have no billed cost yet; use relative ladder rung distance as proxy.
    let rung_savings = (incumbent_idx - idx) as f64 / incumbent_idx as f64;
    rung_savings >= min_savings_ratio
}

/// Runs [`pick_with_estimator`] to obtain the incumbent, then optionally selects a cheaper
/// untried or under-sampled (`samples < MIN_SAMPLES`) challenger from `req.route.ladder` when
/// exploration is explicitly enabled, budgeted, and safe for `ctx`.
///
/// Pure and deterministic (no RNG, no network, no I/O).
pub fn pick_with_exploration(
    req: &PickRequest,
    task_class: Option<&str>,
    estimator: &Estimator,
    config: &ExploreConfig,
    ctx: &ExploreTaskContext,
    state: &mut ExploreState,
) -> ExploreDecision {
    let incumbent = pick_with_estimator(req, task_class, estimator);

    if !state.has_budget(config) || !ctx.is_eligible() {
        return keep(incumbent);
    }
    if req.host == Host::Advisory || req.tier == Tier::Reasoning {
        return keep(incumbent);
    }
    if req.flags.security || req.flags.destructive || req.flags.review {
        return keep(incumbent);
    }
    if req
        .flags
        .pinned
        .as_deref()
        .map(str::trim)
        .is_some_and(|m| !m.is_empty())
    {
        return keep(incumbent);
    }
    let Some(class) = task_class.and_then(norm_class) else {
        return keep(incumbent);
    };
    let Some(incumbent_model) = incumbent
        .pick
        .model
        .as_deref()
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string)
    else {
        return keep(incumbent);
    };

    let Some(incumbent_idx) = req
        .route
        .ladder
        .iter()
        .position(|m| m.trim() == incumbent_model)
    else {
        return keep(incumbent);
    };
    if incumbent_idx == 0 {
        return keep(incumbent);
    }

    let incumbent_cost = estimator
        .stats(&class, &incumbent_model)
        .map(|s| s.mean_cost_usd);

    // Deterministic cheapest-first scan over rungs strictly below the incumbent.
    let challenger = req.route.ladder[..incumbent_idx]
        .iter()
        .enumerate()
        .find_map(|(idx, raw_model)| {
            let candidate = raw_model.trim();
            if candidate.is_empty() || candidate == incumbent_model {
                return None;
            }
            let stats = estimator.stats(&class, candidate);
            let samples = stats.map_or(0, |s| s.samples);
            if samples >= MIN_SAMPLES {
                return None;
            }
            let challenger_cost = stats.map(|s| s.mean_cost_usd);
            if let (Some(cap), Some(c_cost)) = (config.max_cost_usd, challenger_cost)
                && state.cost_spent_usd + c_cost > cap
            {
                return None;
            }
            savings_ok(
                idx,
                incumbent_idx,
                challenger_cost,
                incumbent_cost,
                config.min_savings_ratio,
            )
            .then(|| (candidate.to_string(), samples))
        });

    let Some((challenger_model, samples)) = challenger else {
        return keep(incumbent);
    };

    state.explorations_spent += 1;
    let basis = incumbent.basis;
    let incumbent_reason = incumbent.pick.reason;
    let pick = Pick {
        model: Some(challenger_model.clone()),
        reason: format!(
            "explore: trying `{challenger_model}` ({samples}/{MIN_SAMPLES} samples for `{class}`) with escalation target `{incumbent_model}` (incumbent: {incumbent_reason})"
        ),
        ..incumbent.pick
    };

    ExploreDecision {
        decision: Decision { pick, basis },
        explored: true,
        escalation_target: Some(incumbent_model),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routing_estimator::Sample;
    use crate::{Route, Source, TaskFlags};

    const LO: &str = "lo";
    const MID: &str = "mid";
    const HI: &str = "hi";

    fn route() -> Route {
        Route {
            provider: "p".into(),
            source: Source::Manual,
            ladder: vec![LO.into(), MID.into(), HI.into()],
        }
    }

    fn safe_ctx() -> ExploreTaskContext {
        ExploreTaskContext {
            low_risk: true,
            reversible: true,
            has_verifiable_signal: true,
        }
    }

    fn enabled_config(max_explorations: u32) -> ExploreConfig {
        ExploreConfig {
            enabled: true,
            max_explorations,
            max_cost_usd: None,
            min_savings_ratio: 0.10,
        }
    }

    fn req<'a>(route: &'a Route, tier: Tier, flags: &'a TaskFlags) -> PickRequest<'a> {
        PickRequest {
            route,
            tier,
            flags,
            host: Host::Steerable,
            seat: None,
        }
    }

    fn samples(class: &str, model: &str, n: usize, resolved: usize, cost: f64) -> Vec<Sample> {
        (0..n)
            .map(|i| Sample {
                task_class: class.into(),
                model: model.into(),
                cost_usd: Some(cost),
                retries: 0,
                escalations: 0,
                resolved: i < resolved,
            })
            .collect()
    }

    #[test]
    fn routing_explore_off_by_default() {
        let cfg = ExploreConfig::default();
        assert!(!cfg.enabled);

        let r = route();
        let flags = TaskFlags::default();
        let est = Estimator::default();
        let mut state = ExploreState::new();

        let res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("lint"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );

        assert!(!res.explored);
        assert_eq!(res.escalation_target, None);
        assert_eq!(res.fallback_model(), None);
        assert_eq!(res.decision.pick.model.as_deref(), Some(MID));
        assert_eq!(state.explorations_spent, 0);
    }

    #[test]
    fn routing_explore_budget_cap_enforced() {
        let cfg = enabled_config(2);
        let r = route();
        let flags = TaskFlags::default();
        let est = Estimator::default();
        let mut state = ExploreState::new();

        for expected_spent in 1..=2 {
            let res = pick_with_exploration(
                &req(&r, Tier::Executor, &flags),
                Some("lint"),
                &est,
                &cfg,
                &safe_ctx(),
                &mut state,
            );
            assert!(res.explored);
            assert_eq!(res.decision.pick.model.as_deref(), Some(LO));
            assert_eq!(res.escalation_target.as_deref(), Some(MID));
            assert_eq!(state.explorations_spent, expected_spent);
            assert_eq!(state.remaining_explorations(&cfg), 2 - expected_spent);
        }

        // Third call must not explore once budget is exhausted.
        let res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("lint"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(!res.explored);
        assert_eq!(res.escalation_target, None);
        assert_eq!(res.decision.pick.model.as_deref(), Some(MID));
        assert_eq!(state.explorations_spent, 2);
        assert_eq!(state.budget(&cfg).remaining_explorations, 0);
    }

    #[test]
    fn routing_explore_cost_cap_enforced() {
        let mut cfg = enabled_config(10);
        cfg.max_cost_usd = Some(0.05);
        let r = route();
        let flags = TaskFlags::default();
        let est = Estimator::default();
        let mut state = ExploreState::new();

        let first = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("lint"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(first.explored);
        state.record_cost(0.05);
        assert_eq!(state.remaining_cost_usd(&cfg), Some(0.0));

        let second = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("lint"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(!second.explored);
        assert_eq!(second.escalation_target, None);
        assert_eq!(second.decision.pick.model.as_deref(), Some(MID));
    }

    #[test]
    fn routing_explore_refuses_unsafe_or_unverifiable_context() {
        let cfg = enabled_config(5);
        let r = route();
        let flags = TaskFlags::default();
        let est = Estimator::default();

        let ineligible = [
            ExploreTaskContext {
                low_risk: false,
                reversible: true,
                has_verifiable_signal: true,
            },
            ExploreTaskContext {
                low_risk: true,
                reversible: false,
                has_verifiable_signal: true,
            },
            ExploreTaskContext {
                low_risk: true,
                reversible: true,
                has_verifiable_signal: false,
            },
        ];

        for ctx in ineligible {
            let mut state = ExploreState::new();
            let res = pick_with_exploration(
                &req(&r, Tier::Executor, &flags),
                Some("lint"),
                &est,
                &cfg,
                &ctx,
                &mut state,
            );
            assert!(!res.explored);
            assert_eq!(res.escalation_target, None);
            assert_eq!(res.decision.pick.model.as_deref(), Some(MID));
            assert_eq!(state.explorations_spent, 0);
        }
    }

    #[test]
    fn routing_explore_refuses_reasoning_and_guardrail_floors() {
        let cfg = enabled_config(5);
        let r = route();
        let est = Estimator::default();

        let default_flags = TaskFlags::default();
        let mut state = ExploreState::new();
        let reasoning_res = pick_with_exploration(
            &req(&r, Tier::Reasoning, &default_flags),
            Some("lint"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(!reasoning_res.explored);
        assert_eq!(reasoning_res.decision.pick.model.as_deref(), Some(HI));
        assert_eq!(state.explorations_spent, 0);

        let floor_cases = [
            TaskFlags {
                security: true,
                ..Default::default()
            },
            TaskFlags {
                destructive: true,
                ..Default::default()
            },
            TaskFlags {
                review: true,
                ..Default::default()
            },
        ];
        for flags in floor_cases {
            let mut floor_state = ExploreState::new();
            let res = pick_with_exploration(
                &req(&r, Tier::Executor, &flags),
                Some("lint"),
                &est,
                &cfg,
                &safe_ctx(),
                &mut floor_state,
            );
            assert!(!res.explored);
            assert_eq!(res.escalation_target, None);
            assert_eq!(res.decision.pick.model.as_deref(), Some(MID));
            assert_eq!(floor_state.explorations_spent, 0);
        }
    }

    #[test]
    fn routing_explore_selects_untried_cheaper_challenger_with_escalation_target() {
        let cfg = enabled_config(3);
        let r = route();
        let flags = TaskFlags::default();
        // `MID` has full baseline samples; `LO` is untried (0 samples).
        let est = Estimator::from_samples(&samples("tests", MID, MIN_SAMPLES, MIN_SAMPLES, 0.20));
        let mut state = ExploreState::new();

        let res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("tests"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );

        assert!(res.explored);
        assert_eq!(res.decision.pick.model.as_deref(), Some(LO));
        assert_eq!(res.escalation_target.as_deref(), Some(MID));
        assert_eq!(res.fallback_model(), Some(MID));
        assert!(res.decision.pick.reason.starts_with("explore:"));
        assert_eq!(state.explorations_spent, 1);
    }

    #[test]
    fn routing_explore_skips_fully_sampled_challenger_and_cheapest_incumbent() {
        let cfg = enabled_config(3);
        let r = route();
        let flags = TaskFlags::default();
        let mut all_samples = samples("tests", MID, MIN_SAMPLES, MIN_SAMPLES, 0.20);
        // `LO` already has MIN_SAMPLES and is more expensive per resolved task, so neither
        // estimator nor exploration should pick it.
        all_samples.extend(samples("tests", LO, MIN_SAMPLES, 1, 0.20));
        let est = Estimator::from_samples(&all_samples);
        let mut state = ExploreState::new();

        let res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("tests"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(!res.explored);
        assert_eq!(res.decision.pick.model.as_deref(), Some(MID));

        // Mechanical tier already picks `LO` (rung 0) when there is no cheaper rung.
        let empty_est = Estimator::default();
        let mech_res = pick_with_exploration(
            &req(&r, Tier::Mechanical, &flags),
            Some("tests"),
            &empty_est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(!mech_res.explored);
        assert_eq!(mech_res.decision.pick.model.as_deref(), Some(LO));
        assert_eq!(state.explorations_spent, 0);
    }

    #[test]
    fn routing_explore_zero_cost_incumbent_rejects_costlier_challenger() {
        let cfg = enabled_config(3);
        let r = route();
        let flags = TaskFlags::default();
        // `MID` is free (`0.0` billed cost) with full samples; `LO` is under-sampled and costlier (`0.05`).
        let mut all_samples = samples("tests", MID, MIN_SAMPLES, MIN_SAMPLES, 0.0);
        all_samples.extend(samples("tests", LO, 1, 1, 0.05));
        let est = Estimator::from_samples(&all_samples);
        let mut state = ExploreState::new();

        let res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("tests"),
            &est,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(
            !res.explored,
            "zero-cost incumbent must not explore a costlier challenger: {res:?}"
        );
        assert_eq!(res.decision.pick.model.as_deref(), Some(MID));
        assert_eq!(state.explorations_spent, 0);

        // Even an untried challenger cannot beat a $0.00 incumbent when min_savings_ratio > 0.
        let free_only =
            Estimator::from_samples(&samples("tests", MID, MIN_SAMPLES, MIN_SAMPLES, 0.0));
        let untried_res = pick_with_exploration(
            &req(&r, Tier::Executor, &flags),
            Some("tests"),
            &free_only,
            &cfg,
            &safe_ctx(),
            &mut state,
        );
        assert!(
            !untried_res.explored,
            "zero-cost incumbent must not explore untried challenger when savings > 0: {untried_res:?}"
        );
        assert_eq!(untried_res.decision.pick.model.as_deref(), Some(MID));
    }
}
