//! `footnote_route` and `footnote_route_outcome`.

use super::args::{optional_bool, optional_text};
use super::{MAX_FILTER, SessionMeta, Shared};
use anyhow::{Result, bail, ensure};
use serde_json::{Value, json};

/// The listed schemas carry names, types and enums only (#532): bounds, lengths and unknown arguments are enforced by the
/// server (`known_args` and each tool's own checks), and the untrusted-data warning is stated once in `initialize`.
pub(super) fn route_tool(
    shared: &Shared,
    args: &Value,
    session_meta: &SessionMeta,
) -> Result<Value> {
    let state = crate::state::state_dir().ok();
    route_tool_in(shared, args, session_meta, state.as_deref(), |k| {
        std::env::var(k).ok()
    })
}

/// [`route_tool`] with the state dir and environment lookup injected, so tests never read the host's.
pub(super) fn route_tool_in(
    shared: &Shared,
    args: &Value,
    session_meta: &SessionMeta,
    state: Option<&std::path::Path>,
    env: impl Fn(&str) -> Option<String>,
) -> Result<Value> {
    use footnote_core::routing::{
        Basis, DecisionRecord, PickRequest, TaskFlags, Tier, append_decision,
        estimator_shadow_enabled, host_for, new_decision_id, pick, pick_with_estimator,
        read_estimator, resolve_route,
    };

    let task = args["task"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("`task` must be a non-empty string"))?;
    ensure!(
        task.len() <= 8192,
        "`task` exceeds 8192 bytes ({})",
        task.len()
    );

    let cls = footnote_fellowship::classify(task);
    let tier = match optional_text(args, "tier", 32)?.as_deref() {
        Some("mechanical") => Tier::Mechanical,
        Some("executor") => Tier::Executor,
        Some("reasoning") => Tier::Reasoning,
        Some(other) => bail!("invalid `tier`: {other}"),
        None => cls.tier,
    };

    let security = optional_bool(args, "security")? || cls.floor;
    let destructive = optional_bool(args, "destructive")?;
    let review = optional_bool(args, "review")?;
    let floor = security || destructive || review;
    let pinned = optional_text(args, "pinned", 120)?;
    let seat = optional_text(args, "seat", 120)?;
    let used_model = optional_text(args, "used_model", 120)?.or_else(|| session_meta.model.clone());
    let explicit_provider = optional_text(args, "provider", 120)?;
    let task_class = optional_text(args, "task_class", 120)?;

    let detected_route = resolve_route(
        state,
        session_meta.client_agent.as_deref(),
        explicit_provider.as_deref(),
        &env,
    );

    let decision_id = new_decision_id()?;
    let ts_ms = footnote_core::now_ms();
    let task_sha256 = footnote_core::hash(task.as_bytes());
    let log_path = shared.routing_log_path()?;
    let estimator_shadow = estimator_shadow_enabled(state, &env);

    let (
        provider,
        provider_source,
        chosen_model,
        out_seat,
        advisory,
        reason,
        would_switch_to,
        would_switch_reason,
    ) = if let Some(route) = detected_route {
        let host = host_for(state, &route.provider);
        let is_advisory = host == footnote_core::routing::Host::Advisory;
        let flags = TaskFlags {
            security,
            destructive,
            review,
            pinned,
        };
        let req = PickRequest {
            route: &route,
            tier,
            flags: &flags,
            host,
            seat: seat.as_deref(),
        };
        let picked = pick(&req);
        let (would_switch_to, would_switch_reason) = if estimator_shadow {
            let effective_class = task_class.as_deref().unwrap_or(match tier {
                Tier::Mechanical => "mechanical",
                Tier::Executor => "executor",
                Tier::Reasoning => "reasoning",
            });
            read_estimator(&log_path)
                .ok()
                .map(|est| pick_with_estimator(&req, Some(effective_class), &est))
                .filter(|d| d.basis == Basis::Estimator)
                .map(|d| (d.pick.model, Some(d.pick.reason)))
                .unwrap_or((None, None))
        } else {
            (None, None)
        };
        (
            Some(picked.provider),
            Some(route.source),
            picked.model,
            picked.seat,
            is_advisory,
            picked.reason,
            would_switch_to,
            would_switch_reason,
        )
    } else {
        (
            None,
            None,
            None,
            seat,
            false,
            "no provider detected; set provider or routing.provider".to_string(),
            None,
            None,
        )
    };

    let record = DecisionRecord {
        kind: "decision".to_string(),
        decision_id: decision_id.clone(),
        ts_ms,
        session: session_meta.session.clone(),
        client: session_meta.client_agent.clone(),
        task_sha256,
        task_len: task.len(),
        provider: provider.clone(),
        provider_source,
        tier,
        floor,
        advisory,
        chosen_model: chosen_model.clone(),
        used_model,
        seat: out_seat.clone(),
        reason: reason.clone(),
        shadow: true,
        would_switch_to: would_switch_to.clone(),
        would_switch_reason: would_switch_reason.clone(),
    };
    append_decision(&log_path, &record)?;

    let mut out = json!({
        "decision_id": decision_id,
        "provider": provider,
        "model": chosen_model,
        "seat": out_seat,
        "tier": tier,
        "floor": floor,
        "advisory": advisory,
        "reason": reason,
        "shadow": true,
    });
    if let (Some(switch_model), Some(obj)) = (would_switch_to, out.as_object_mut()) {
        obj.insert("would_switch_to".into(), json!(switch_model));
        if let Some(switch_reason) = would_switch_reason {
            obj.insert("would_switch_reason".into(), json!(switch_reason));
        }
    }
    Ok(out)
}

pub(super) fn route_outcome_tool(shared: &Shared, args: &Value) -> Result<Value> {
    use footnote_core::routing::{
        BilledCost, OutcomeRecord, SignalInputs, append_outcome, resolve_outcome,
    };

    if args.get("estimated_cost_usd").is_some() || args.get("estimated").is_some() {
        bail!("estimated cost cannot be stored; pass billed_cost_usd or quota_burn");
    }

    const ALLOWED: &[&str] = &[
        "decision_id",
        "model_used",
        "task_class",
        "turns",
        "retries",
        "escalations",
        "escalated_to",
        "tests_passed",
        "build_passed",
        "user_reprompted",
        "escalated",
        "billed_cost_usd",
        "billed_input_tokens",
        "billed_output_tokens",
        "billed_cache_read_tokens",
        "billed_cache_write_tokens",
        "quota_burn",
        "quota_unit",
    ];
    if let Some(obj) = args.as_object() {
        for key in obj.keys() {
            ensure!(
                ALLOWED.contains(&key.as_str()),
                "unknown argument `{key}` for footnote_route_outcome"
            );
        }
    }

    let decision_id = args["decision_id"]
        .as_str()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("decision_id is required"))?;
    ensure!(
        decision_id.chars().count() <= 64,
        "decision_id must be at most 64 characters"
    );

    let opt_str = |key: &str| -> Result<Option<String>> {
        let text = |v: &Value| {
            v.as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
        };
        let value = optional_as(args, key, "a non-empty string", text)?;
        if let Some(s) = &value {
            ensure!(
                s.chars().count() <= MAX_FILTER,
                "{key} must be at most {MAX_FILTER} characters"
            );
        }
        Ok(value)
    };
    // Unlike the others, an explicit `null` is refused here.
    let opt_u32 = |key: &str, default: u32| -> Result<u32> {
        let Some(v) = args.get(key) else {
            return Ok(default);
        };
        v.as_u64()
            .and_then(|x| u32::try_from(x).ok())
            .ok_or_else(|| anyhow::anyhow!("{key} must be a non-negative integer"))
    };
    let opt_u64 = |key: &str| optional_as(args, key, "a non-negative integer", Value::as_u64);
    let opt_f64 = |key: &str| optional_as(args, key, "a number", Value::as_f64);
    let opt_bool = |key: &str| optional_as(args, key, "a boolean", Value::as_bool);

    let turns = opt_u32("turns", 1)?;
    let retries = opt_u32("retries", 0)?;
    let escalations = opt_u32("escalations", 0)?;
    let escalated = opt_bool("escalated")?.unwrap_or(escalations > 0);
    let signal = resolve_outcome(&SignalInputs {
        tests_passed: opt_bool("tests_passed")?,
        build_passed: opt_bool("build_passed")?,
        user_reprompted: opt_bool("user_reprompted")?,
        escalated,
    });

    let billed = BilledCost {
        billed_cost_usd: opt_f64("billed_cost_usd")?,
        billed_input_tokens: opt_u64("billed_input_tokens")?,
        billed_output_tokens: opt_u64("billed_output_tokens")?,
        billed_cache_read_tokens: opt_u64("billed_cache_read_tokens")?,
        billed_cache_write_tokens: opt_u64("billed_cache_write_tokens")?,
        quota_burn: opt_f64("quota_burn")?,
        quota_unit: opt_str("quota_unit")?,
    };
    billed.validate()?;

    let ts_ms = footnote_core::now_ms();

    let record = OutcomeRecord {
        kind: "outcome".to_string(),
        decision_id: decision_id.to_string(),
        ts_ms,
        model_used: opt_str("model_used")?,
        task_class: opt_str("task_class")?,
        turns,
        retries,
        escalations,
        escalated_to: opt_str("escalated_to")?,
        billed: billed.clone(),
        cost_source: "billed".to_string(),
        resolved: signal.resolved,
        signal: signal.signal,
        confidence: signal.confidence,
        low_confidence: signal.low_confidence,
    };

    let log_path = shared.routing_log_path()?;
    append_outcome(&log_path, &record)?;

    Ok(json!({
        "decision_id": decision_id,
        "linked": true,
        "resolved": signal.resolved,
        "signal": signal.signal,
        "confidence": signal.confidence,
        "low_confidence": signal.low_confidence,
        "cost_source": "billed",
        "billed": billed,
        "turns": turns,
        "retries": retries,
        "escalations": escalations,
    }))
}

/// An outcome field that may be left out or `null`; anything `get` refuses is an error naming `what`.
fn optional_as<'a, T>(
    args: &'a Value,
    key: &str,
    what: &str,
    get: impl FnOnce(&'a Value) -> Option<T>,
) -> Result<Option<T>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => get(v)
            .map(Some)
            .ok_or_else(|| anyhow::anyhow!("{key} must be {what}")),
    }
}
