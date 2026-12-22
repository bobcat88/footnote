// SPDX-License-Identifier: Apache-2.0
// Copyright 2026 Johan P. Part of Footnote, https://gitlab.com/johanproust/footnote.

//! Layer 2 routing (#268): expected cost per resolved task, per `(task_class, model)`, and the rule that decides when
//! it may override the Layer 1 picker ([`pick`]). Pure functions over a slice of samples; reading the routing log
//! lives in `footnote-core`.
//!
//! # The estimate
//!
//! For one pair, over its priced samples: `cost_per_resolved = mean_billed_cost / P(resolved)`, which equals
//! `total_billed_cost / resolved_count`. Billed cost is the whole record, so retry turns are already inside it and
//! adding the retry count again would double count. A task that escalated to a stronger model is not resolved by
//! this model, whatever its `resolved` flag says. A pair with no resolved task has no estimate (`None`), never an
//! infinite or `NaN` one. Samples without a finite, non-negative cost are skipped. Cost is billed USD only; token
//! counts are never converted. shortcut: USD-only, upgrade when `usage.rs` pricing can price a tokens-only log.
//!
//! # The switch-over rule
//!
//! Layer 1 stays in charge unless all of these hold, checked per pair; a failed check returns exactly Layer 1's
//! [`Pick`], so `footnote_route` output is unchanged without data:
//! 1. The host is steerable, nothing is pinned, the ladder is non-empty (what [`pick`] already enforces).
//! 2. No guardrail floor flag (security, destructive, review) and the tier is not `Reasoning`: those never move.
//! 3. The task has a class and Layer 1's model has at least [`MIN_SAMPLES`] priced samples for it (the baseline).
//! 4. Another rung has at least [`MIN_SAMPLES`] priced samples, at least [`MIN_RESOLVED`] resolved ones and a
//!    resolve rate of at least [`MIN_RESOLVE_RATE`] (a new model or thin data is never tried blind).
//! 5. That rung's cost per resolved task is at least [`SWITCH_MARGIN`] below the baseline's, so noise does not flap
//!    the choice. A baseline with no resolved task counts as infinitely expensive.
//!
//! Among the rungs that pass 4 and 5, the cheapest cost per resolved task wins; a tie goes to the lower rung.

use crate::{Host, Pick, PickRequest, Tier, pick};
use std::collections::BTreeMap;

/// Priced samples a `(task_class, model)` pair needs before the estimator may use it.
pub const MIN_SAMPLES: usize = 20;
/// Resolved samples a challenger pair needs, so its cost per resolved task rests on more than a lucky run.
pub const MIN_RESOLVED: usize = 5;
/// Lowest resolve rate a challenger may have: below it the cheapness is a quality loss, not a saving.
pub const MIN_RESOLVE_RATE: f64 = 0.5;
/// A challenger must cost at least this fraction less per resolved task than the baseline to take over.
pub const SWITCH_MARGIN: f64 = 0.10;

/// One finished task attempt from the routing log.
#[derive(Clone, Debug, PartialEq)]
pub struct Sample {
    pub task_class: String,
    pub model: String,
    /// Billed cost of the whole record, retries included. `None` or not finite and non-negative: skipped.
    pub cost_usd: Option<f64>,
    pub retries: u32,
    pub escalations: u32,
    pub resolved: bool,
}

/// What the log says about one `(task_class, model)` pair.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PairStats {
    /// Priced samples.
    pub samples: usize,
    /// Samples this model resolved itself (resolved and not escalated).
    pub resolved: usize,
    pub mean_cost_usd: f64,
    pub mean_retries: f64,
    /// `resolved / samples`.
    pub p_resolved: f64,
    /// `None` when nothing was resolved.
    pub cost_per_resolved_usd: Option<f64>,
}

#[derive(Clone, Copy, Default)]
struct Acc {
    samples: usize,
    resolved: usize,
    cost: f64,
    retries: u64,
}

/// Per-pair statistics built from samples.
#[derive(Clone, Debug, Default)]
#[must_use]
pub struct Estimator {
    pairs: BTreeMap<String, BTreeMap<String, PairStats>>,
}

/// Task classes compare case-insensitively and trimmed; blank means no class.
pub(crate) fn norm_class(class: &str) -> Option<String> {
    let c = class.trim().to_lowercase();
    (!c.is_empty()).then_some(c)
}

fn norm_class_cow(class: &str) -> Option<std::borrow::Cow<'_, str>> {
    let c = class.trim();
    if c.is_empty() {
        return None;
    }
    if c.is_ascii() && !c.bytes().any(|b| b.is_ascii_uppercase()) {
        Some(std::borrow::Cow::Borrowed(c))
    } else {
        Some(std::borrow::Cow::Owned(c.to_lowercase()))
    }
}

impl Estimator {
    /// Fold borrowed samples into per-pair statistics. Malformed samples (no class, no model, unusable cost) are skipped.
    pub fn from_samples<'a>(samples: impl IntoIterator<Item = &'a Sample>) -> Self {
        Self::fold_samples(samples.into_iter().map(|s| {
            (
                s.task_class.as_str(),
                s.model.as_str(),
                s.cost_usd,
                s.retries,
                s.escalations,
                s.resolved,
            )
        }))
    }

    /// Fold owned samples into per-pair statistics without requiring a slice of borrowed samples.
    pub fn from_samples_owned(samples: impl IntoIterator<Item = Sample>) -> Self {
        let mut acc: BTreeMap<String, BTreeMap<String, Acc>> = BTreeMap::new();
        for s in samples {
            Self::push_acc(
                &mut acc,
                &s.task_class,
                &s.model,
                s.cost_usd,
                s.retries,
                s.escalations,
                s.resolved,
            );
        }
        Self::finish_acc(acc)
    }

    fn fold_samples<'a>(
        samples: impl IntoIterator<Item = (&'a str, &'a str, Option<f64>, u32, u32, bool)>,
    ) -> Self {
        let mut acc: BTreeMap<String, BTreeMap<String, Acc>> = BTreeMap::new();
        for (task_class, model, cost_usd, retries, escalations, resolved) in samples {
            Self::push_acc(
                &mut acc,
                task_class,
                model,
                cost_usd,
                retries,
                escalations,
                resolved,
            );
        }
        Self::finish_acc(acc)
    }

    fn push_acc(
        acc: &mut BTreeMap<String, BTreeMap<String, Acc>>,
        task_class: &str,
        model: &str,
        cost_usd: Option<f64>,
        retries: u32,
        escalations: u32,
        resolved: bool,
    ) {
        let model = model.trim();
        let (Some(class), false) = (norm_class_cow(task_class), model.is_empty()) else {
            return;
        };
        let Some(cost) = cost_usd.filter(|c| c.is_finite() && *c >= 0.0) else {
            return;
        };
        let by_model = if let Some(m) = acc.get_mut(class.as_ref()) {
            m
        } else {
            acc.entry(class.into_owned()).or_default()
        };
        let a = if let Some(a) = by_model.get_mut(model) {
            a
        } else {
            by_model.entry(model.to_string()).or_default()
        };
        a.samples += 1;
        a.cost += cost;
        a.retries += u64::from(retries);
        a.resolved += usize::from(resolved && escalations == 0);
    }

    fn finish_acc(acc: BTreeMap<String, BTreeMap<String, Acc>>) -> Self {
        let pairs = acc
            .into_iter()
            .filter_map(|(class, models)| {
                let inner: BTreeMap<String, PairStats> = models
                    .into_iter()
                    .filter_map(|(model, a)| {
                        let n = a.samples as f64;
                        let (mean_cost, mean_retries) = (a.cost / n, a.retries as f64 / n);
                        if !(mean_cost.is_finite() && n > 0.0) {
                            return None;
                        }
                        let p = a.resolved as f64 / n;
                        let per_resolved = (a.resolved > 0)
                            .then(|| mean_cost / p)
                            .filter(|c| c.is_finite());
                        Some((
                            model,
                            PairStats {
                                samples: a.samples,
                                resolved: a.resolved,
                                mean_cost_usd: mean_cost,
                                mean_retries,
                                p_resolved: p,
                                cost_per_resolved_usd: per_resolved,
                            },
                        ))
                    })
                    .collect();
                (!inner.is_empty()).then_some((class, inner))
            })
            .collect();
        Self { pairs }
    }

    /// Statistics of one pair, whatever the sample size.
    #[must_use]
    pub fn stats(&self, task_class: &str, model: &str) -> Option<&PairStats> {
        let model = model.trim();
        if model.is_empty() {
            return None;
        }
        let class = norm_class_cow(task_class)?;
        self.pairs.get(class.as_ref())?.get(model)
    }
}

/// Which layer made the choice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Basis {
    /// The static tier picker, [`pick`].
    Layer1,
    /// The estimator overrode Layer 1 for this pair.
    Estimator,
}

/// A pick and the layer behind it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[must_use]
pub struct Decision {
    pub pick: Pick,
    pub basis: Basis,
}

fn challenger_ok(s: &PairStats) -> bool {
    s.samples >= MIN_SAMPLES && s.resolved >= MIN_RESOLVED && s.p_resolved >= MIN_RESOLVE_RATE
}

/// [`pick`], then the switch-over rule from the module docs. Never lowers a floor; falls back to Layer 1 per pair.
pub fn pick_with_estimator(
    req: &PickRequest,
    task_class: Option<&str>,
    estimator: &Estimator,
) -> Decision {
    let layer1 = pick(req);
    let keep = |pick: Pick| Decision {
        pick,
        basis: Basis::Layer1,
    };
    let flags = req.flags;
    let floor = flags.security || flags.destructive || flags.review;
    let pinned = flags
        .pinned
        .as_deref()
        .map(str::trim)
        .is_some_and(|m| !m.is_empty());
    let (Some(class), Some(base_model)) = (
        task_class.and_then(norm_class),
        layer1.model.as_deref().map(str::trim),
    ) else {
        return keep(layer1);
    };
    if floor || pinned || req.tier == Tier::Reasoning || req.host == Host::Advisory {
        return keep(layer1);
    }
    let Some(base) = estimator
        .stats(&class, base_model)
        .filter(|s| s.samples >= MIN_SAMPLES)
    else {
        return keep(layer1);
    };
    let bar = base
        .cost_per_resolved_usd
        .map_or(f64::INFINITY, |c| c * (1.0 - SWITCH_MARGIN));
    let best = req
        .route
        .ladder
        .iter()
        .filter(|m| m.trim() != base_model)
        .filter_map(|m| {
            let s = estimator.stats(&class, m)?;
            let cost = s.cost_per_resolved_usd.filter(|_| challenger_ok(s))?;
            (cost < bar).then_some((m, s, cost))
        })
        // `min_by` keeps the first minimum, so a tie goes to the lower (cheaper) rung.
        .min_by(|a, b| a.2.total_cmp(&b.2));
    let Some((model, s, cost)) = best else {
        return keep(layer1);
    };
    let base_txt = base
        .cost_per_resolved_usd
        .map_or_else(|| "no resolved task".to_string(), |c| format!("${c:.4}"));
    Decision {
        pick: Pick {
            model: Some(model.trim().to_string()),
            reason: format!(
                "estimator: `{}` ${cost:.4} per resolved `{class}` task over {} samples beats `{base_model}` {base_txt} over {} (layer 1: {})",
                model.trim(),
                s.samples,
                base.samples,
                layer1.reason
            ),
            ..layer1
        },
        basis: Basis::Estimator,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// `n` samples of `model`, `resolved` of them resolved, each billed `cost`.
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

    fn run(
        est: &Estimator,
        class: Option<&str>,
        tier: Tier,
        flags: &TaskFlags,
        host: Host,
    ) -> Decision {
        let r = route();
        pick_with_estimator(
            &PickRequest {
                route: &r,
                tier,
                flags,
                host,
                seat: None,
            },
            class,
            est,
        )
    }

    fn est(parts: &[Vec<Sample>]) -> Estimator {
        Estimator::from_samples(parts.iter().flatten())
    }

    fn go(e: &Estimator, tier: Tier) -> Decision {
        run(
            e,
            Some("bugfix"),
            tier,
            &TaskFlags::default(),
            Host::Steerable,
        )
    }

    fn layer1(tier: Tier, flags: &TaskFlags) -> Pick {
        let r = route();
        pick(&PickRequest {
            route: &r,
            tier,
            flags,
            host: Host::Steerable,
            seat: None,
        })
    }

    #[test]
    fn routing_estimator_formula_is_cost_over_resolve_rate() {
        // 10 samples at $1 each, 4 resolved: mean 1.0 / p 0.4 = 2.5 = total 10 / 4.
        let e = est(&[samples("bugfix", MID, 10, 4, 1.0)]);
        let s = e.stats("  BugFix ", MID).unwrap();
        assert_eq!((s.samples, s.resolved), (10, 4));
        assert!((s.p_resolved - 0.4).abs() < 1e-12);
        assert!((s.cost_per_resolved_usd.unwrap() - 2.5).abs() < 1e-12);
    }

    #[test]
    fn routing_estimator_retries_are_not_double_counted_and_escalations_are_not_resolved() {
        let mut v = samples("bugfix", MID, 4, 4, 2.0);
        v[0].retries = 3;
        v[1].escalations = 1; // resolved by a stronger model, not by this one
        let s = *est(&[v]).stats("bugfix", MID).unwrap();
        assert_eq!(s.resolved, 3);
        assert!((s.mean_cost_usd - 2.0).abs() < 1e-12);
        assert!((s.mean_retries - 0.75).abs() < 1e-12);
        assert!((s.cost_per_resolved_usd.unwrap() - 8.0 / 3.0).abs() < 1e-12);
    }

    #[test]
    fn routing_estimator_zero_resolved_has_no_estimate_and_never_nan() {
        let e = est(&[samples("bugfix", LO, 30, 0, 0.5)]);
        let s = e.stats("bugfix", LO).unwrap();
        assert_eq!((s.resolved, s.cost_per_resolved_usd), (0, None));
        assert!(s.p_resolved == 0.0 && s.mean_cost_usd.is_finite());
    }

    #[test]
    fn routing_estimator_malformed_and_empty_logs_fall_back_to_layer1() {
        let bad = |cost: Option<f64>, class: &str, model: &str| Sample {
            task_class: class.into(),
            model: model.into(),
            cost_usd: cost,
            retries: 0,
            escalations: 0,
            resolved: true,
        };
        let mut v = vec![
            bad(None, "bugfix", MID),
            bad(Some(f64::NAN), "bugfix", MID),
            bad(Some(f64::INFINITY), "bugfix", MID),
            bad(Some(-1.0), "bugfix", MID),
            bad(Some(1.0), "", MID),
            bad(Some(1.0), "bugfix", "  "),
        ];
        v.push(bad(Some(f64::MAX), "huge", MID));
        v.push(bad(Some(f64::MAX), "huge", MID)); // sum overflows to infinity
        let e = Estimator::from_samples(&v);
        assert!(e.stats("bugfix", MID).is_none());
        assert!(e.stats("huge", MID).is_none());
        for e in [e, Estimator::default()] {
            let d = go(&e, Tier::Executor);
            assert_eq!(d.basis, Basis::Layer1);
            assert_eq!(d.pick, layer1(Tier::Executor, &TaskFlags::default()));
        }
    }

    #[test]
    fn routing_estimator_below_minimum_sample_size_falls_back() {
        let n = MIN_SAMPLES - 1;
        // The challenger is a far better deal, but one sample short.
        let e = est(&[
            samples("bugfix", MID, MIN_SAMPLES, 10, 1.0),
            samples("bugfix", HI, n, n, 0.1),
        ]);
        let d = go(&e, Tier::Executor);
        assert_eq!(d.basis, Basis::Layer1);
        assert_eq!(d.pick.model.as_deref(), Some(MID));
        // At the minimum it takes over.
        let e = est(&[
            samples("bugfix", MID, MIN_SAMPLES, 10, 1.0),
            samples("bugfix", HI, MIN_SAMPLES, MIN_SAMPLES, 0.1),
        ]);
        assert_eq!(go(&e, Tier::Executor).pick.model.as_deref(), Some(HI));
    }

    #[test]
    fn routing_estimator_baseline_without_data_falls_back() {
        let e = est(&[samples("bugfix", HI, 50, 50, 0.1)]);
        let d = go(&e, Tier::Executor);
        assert_eq!(d.basis, Basis::Layer1);
        assert_eq!(d.pick.model.as_deref(), Some(MID));
    }

    #[test]
    fn routing_estimator_picks_the_lower_cost_per_resolved_task() {
        // Layer 1 Executor bar is `mid`: $1.00 at 50% = $2.00 per resolved. `lo` is $0.40 at 100% = $0.40.
        let e = est(&[
            samples("bugfix", MID, 40, 20, 1.0),
            samples("bugfix", LO, 40, 40, 0.4),
        ]);
        let d = go(&e, Tier::Executor);
        assert_eq!(d.basis, Basis::Estimator);
        assert_eq!(d.pick.model.as_deref(), Some(LO));
        assert!(
            d.pick.reason.starts_with("estimator: `lo`"),
            "{}",
            d.pick.reason
        );
        assert!(
            d.pick.reason.contains("layer 1: Executor tier"),
            "{}",
            d.pick.reason
        );
        assert_eq!(d.pick.provider, "p");
    }

    #[test]
    fn routing_estimator_stronger_model_wins_when_the_cheap_one_fails_more() {
        // `lo` is 5x cheaper per attempt but resolves 25%: $0.20/0.25 = $0.80. `hi` is $0.50 at 100% = $0.50.
        let e = est(&[
            samples("bugfix", LO, 40, 10, 0.2),
            samples("bugfix", HI, 40, 40, 0.5),
        ]);
        // Mechanical bar is `lo`: the strong model has the lower cost per resolved task.
        let d = go(&e, Tier::Mechanical);
        assert_eq!(d.basis, Basis::Estimator);
        assert_eq!(d.pick.model.as_deref(), Some(HI));
    }

    #[test]
    fn routing_estimator_needs_a_margin_and_a_decent_resolve_rate() {
        // 5% cheaper: inside the margin, so Layer 1 stays.
        let e = est(&[
            samples("bugfix", MID, 40, 40, 1.0),
            samples("bugfix", LO, 40, 40, 0.95),
        ]);
        assert_eq!(go(&e, Tier::Executor).basis, Basis::Layer1);
        // Far cheaper per resolved task but resolves only 40%: a quality loss, not taken.
        let e = est(&[
            samples("bugfix", MID, 40, 40, 5.0),
            samples("bugfix", LO, 40, 16, 0.5),
        ]);
        assert_eq!(go(&e, Tier::Executor).basis, Basis::Layer1);
        // Too few resolved tasks: a 100%-failing-then-lucky pair is not trusted.
        let e = est(&[
            samples("bugfix", MID, 40, 40, 5.0),
            samples("bugfix", LO, 40, MIN_RESOLVED - 1, 0.001),
        ]);
        assert_eq!(go(&e, Tier::Executor).basis, Basis::Layer1);
    }

    #[test]
    fn routing_estimator_baseline_that_never_resolves_loses_to_any_qualified_model() {
        let e = est(&[
            samples("bugfix", MID, 30, 0, 0.1),
            samples("bugfix", HI, 30, 30, 9.0),
        ]);
        let d = go(&e, Tier::Executor);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Estimator, Some(HI))
        );
        assert!(
            d.pick.reason.contains("no resolved task"),
            "{}",
            d.pick.reason
        );
    }

    #[test]
    fn routing_estimator_ties_go_to_the_lower_rung() {
        let e = est(&[
            samples("bugfix", MID, 40, 40, 5.0),
            samples("bugfix", LO, 40, 40, 1.0),
            samples("bugfix", HI, 40, 40, 1.0),
        ]);
        assert_eq!(go(&e, Tier::Executor).pick.model.as_deref(), Some(LO));
    }

    #[test]
    fn routing_estimator_data_is_per_class_and_per_model() {
        let e = est(&[
            samples("bugfix", MID, 40, 20, 1.0),
            samples("bugfix", LO, 40, 40, 0.4),
        ]);
        // Another class, or no class, has no data: Layer 1.
        for class in [Some("refactor"), Some("  "), None] {
            let d = run(
                &e,
                class,
                Tier::Executor,
                &TaskFlags::default(),
                Host::Steerable,
            );
            assert_eq!(d.basis, Basis::Layer1, "{class:?}");
            assert_eq!(d.pick.model.as_deref(), Some(MID));
        }
        // A new model (not in the log at all) is never chosen over a measured one.
        let r = Route {
            ladder: vec!["new-lo".into(), MID.into(), "new-hi".into()],
            ..route()
        };
        let d = pick_with_estimator(
            &PickRequest {
                route: &r,
                tier: Tier::Executor,
                flags: &TaskFlags::default(),
                host: Host::Steerable,
                seat: None,
            },
            Some("bugfix"),
            &e,
        );
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Layer1, Some(MID))
        );
    }

    #[test]
    fn routing_estimator_floors_never_move() {
        // Data says `lo` is the best deal for every tier and flag.
        let e = est(&[
            samples("bugfix", MID, 40, 20, 1.0),
            samples("bugfix", HI, 40, 40, 9.0),
            samples("bugfix", LO, 40, 40, 0.1),
        ]);
        for flags in [
            TaskFlags {
                security: true,
                ..TaskFlags::default()
            },
            TaskFlags {
                destructive: true,
                ..TaskFlags::default()
            },
            TaskFlags {
                review: true,
                ..TaskFlags::default()
            },
        ] {
            for tier in [Tier::Mechanical, Tier::Executor, Tier::Reasoning] {
                let d = run(&e, Some("bugfix"), tier, &flags, Host::Steerable);
                assert_eq!(d.basis, Basis::Layer1);
                assert_eq!(d.pick, layer1(tier, &flags), "{flags:?} {tier:?}");
            }
        }
        // A Reasoning-tier task stays on the top rung even without a flag.
        let d = go(&e, Tier::Reasoning);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Layer1, Some(HI))
        );
    }

    #[test]
    fn routing_estimator_never_overrides_a_pin_an_advisory_host_or_an_empty_ladder() {
        let e = est(&[
            samples("bugfix", MID, 40, 20, 1.0),
            samples("bugfix", LO, 40, 40, 0.1),
        ]);
        let pinned = TaskFlags {
            pinned: Some("mine".into()),
            ..TaskFlags::default()
        };
        let d = run(&e, Some("bugfix"), Tier::Executor, &pinned, Host::Steerable);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Layer1, Some("mine"))
        );
        let d = run(
            &e,
            Some("bugfix"),
            Tier::Executor,
            &TaskFlags::default(),
            Host::Advisory,
        );
        assert_eq!((d.basis, d.pick.model), (Basis::Layer1, None));
        let empty = Route {
            ladder: vec![],
            ..route()
        };
        let d = pick_with_estimator(
            &PickRequest {
                route: &empty,
                tier: Tier::Executor,
                flags: &TaskFlags::default(),
                host: Host::Steerable,
                seat: None,
            },
            Some("bugfix"),
            &e,
        );
        assert_eq!((d.basis, d.pick.model), (Basis::Layer1, None));
    }

    #[test]
    fn routing_estimator_never_overrides_a_pin_on_a_measured_rung() {
        let e = est(&[
            samples("bugfix", MID, 40, 20, 1.0),
            samples("bugfix", LO, 40, 40, 0.1),
        ]);
        let pinned = TaskFlags {
            pinned: Some(MID.into()),
            ..TaskFlags::default()
        };
        let d = run(&e, Some("bugfix"), Tier::Executor, &pinned, Host::Steerable);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Layer1, Some(MID))
        );
        let padded = TaskFlags {
            pinned: Some(format!(" {MID} ")),
            ..TaskFlags::default()
        };
        let d = run(&e, Some("bugfix"), Tier::Executor, &padded, Host::Steerable);
        assert_eq!(
            (d.basis, d.pick.model.as_deref()),
            (Basis::Layer1, Some(MID))
        );
    }
}
