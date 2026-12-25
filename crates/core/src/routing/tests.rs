use super::estimator::ESTIMATOR_CACHE;
use super::log::{
    DecisionLookup, LockMode, Lookup, MAX_LINE_BYTES, SCAN_CHUNK_BYTES, append_decision_capped,
    append_outcome_capped, backup_path, lock_log, lock_path, rotate_if_full, scan_for_decision,
};
use super::*;
use anyhow::bail;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

fn no_env(_: &str) -> Option<String> {
    None
}

fn state_with(json: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("routing.json"), json).unwrap();
    dir
}

#[test]
fn routing_host_env_providers_are_in_the_provider_table() {
    let l = Ladders::shared();
    assert!(HOST_ENV.iter().all(|(_, p)| l.get(p).is_some()));
}

#[test]
fn routing_resolve_route_uses_builtin_ladder_unless_the_user_set_one() {
    let dir = state_with(r#"{"ladders": {"google": ["mine"]}}"#);
    let r = resolve_route(Some(dir.path()), Some("claude-code"), None, no_env).unwrap();
    assert_eq!((r.provider.as_str(), r.ladder.len()), ("anthropic", 3));
    let r = resolve_route(Some(dir.path()), None, Some("google"), no_env).unwrap();
    assert_eq!(
        (r.source, r.ladder),
        (Source::Manual, vec!["mine".to_string()])
    );
    let r = resolve_route(None, Some("claude"), None, no_env).unwrap();
    assert_eq!((r.source, r.ladder.len()), (Source::ClientName, 3));
    assert!(resolve_route(None, Some("mystery"), None, no_env).is_none());
    assert_eq!(host_for(None, "google"), Host::Advisory);
    assert_eq!(host_for(None, "anthropic"), Host::Steerable);
}

#[test]
fn routing_detect_known_client_name() {
    let dir = state_with(r#"{"ladders": {"anthropic": ["m1", "m2"]}}"#);
    let r = detect_with(dir.path(), Some("Claude-Code"), no_env).unwrap();
    assert_eq!(r.provider, "anthropic");
    assert_eq!(r.source, Source::ClientName);
    assert_eq!(r.ladder, ["m1", "m2"]);
    let r = detect_with(dir.path(), Some("codex-mcp-client"), no_env).unwrap();
    assert_eq!((r.provider.as_str(), r.ladder.len()), ("openai", 0));
}

#[test]
fn routing_detect_env_fallback() {
    let dir = state_with("{}");
    let env = |k: &str| (k == "CODEX_HOME").then(|| "/x".to_string());
    let r = detect_with(dir.path(), Some("mystery"), env).unwrap();
    assert_eq!((r.provider.as_str(), r.source), ("openai", Source::Env));
    // A known client name wins over the environment.
    let r = detect_with(dir.path(), Some("gemini-cli"), env).unwrap();
    assert_eq!(r.provider, "google");
}

#[test]
fn routing_detect_unknown_host_uses_manual_setting() {
    let dir = state_with(r#"{"provider": "google", "ladders": {"google": ["a"]}}"#);
    let r = detect_with(dir.path(), Some("mystery"), no_env).unwrap();
    assert_eq!((r.provider.as_str(), r.source), ("google", Source::Manual));
    assert_eq!(r.ladder, ["a"]);
    let auto = state_with(r#"{"provider": "auto"}"#);
    assert!(detect_with(auto.path(), None, no_env).is_none());
    let empty = tempfile::tempdir().unwrap();
    assert!(detect_with(empty.path(), None, no_env).is_none());
}

#[test]
fn routing_detect_ladder_read_from_config() {
    let dir = state_with(r#"{"ladders": {"openai": ["lo", " ", 3, "hi"]}}"#);
    assert_eq!(ladder(dir.path(), "openai"), ["lo", "hi"]);
    assert!(ladder(dir.path(), "anthropic").is_empty());
    let bad = state_with("not json");
    assert!(ladder(bad.path(), "openai").is_empty());
}

fn route(ladder: &[&str]) -> Route {
    Route {
        provider: "p".into(),
        source: Source::Manual,
        ladder: ladder.iter().map(|m| (*m).to_string()).collect(),
    }
}

fn run(r: &Route, tier: Tier, flags: &TaskFlags, host: Host) -> Pick {
    pick(&PickRequest {
        route: r,
        tier,
        flags,
        host,
        seat: Some("s1"),
    })
}

#[test]
fn routing_pick_cheapest_that_clears_the_bar() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags::default();
    let m = |t| run(&r, t, &f, Host::Steerable).model.unwrap();
    assert_eq!(m(Tier::Mechanical), "lo");
    assert_eq!(m(Tier::Executor), "mid");
    assert_eq!(m(Tier::Reasoning), "hi");
    let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
    assert_eq!((p.provider.as_str(), p.seat.as_deref()), ("p", Some("s1")));
    assert!(!p.reason.contains('\n'));
}

#[test]
fn routing_pick_security_never_cheapest() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags {
        security: true,
        ..TaskFlags::default()
    };
    assert_eq!(
        run(&r, Tier::Mechanical, &f, Host::Steerable)
            .model
            .unwrap(),
        "mid"
    );
}

#[test]
fn routing_pick_destructive_never_cheapest() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags {
        destructive: true,
        ..TaskFlags::default()
    };
    assert_eq!(
        run(&r, Tier::Mechanical, &f, Host::Steerable)
            .model
            .unwrap(),
        "mid"
    );
}

#[test]
fn routing_pick_review_never_cheapest() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags {
        review: true,
        ..TaskFlags::default()
    };
    let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
    assert_eq!(p.model.unwrap(), "mid");
    assert!(p.reason.contains("review"));
    // A tier above the floor is not lowered by it.
    assert_eq!(
        run(&r, Tier::Reasoning, &f, Host::Steerable).model.unwrap(),
        "hi"
    );
}

#[test]
fn routing_pick_pinned_uses_the_pinned_model() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags {
        pinned: Some("mine".into()),
        ..TaskFlags::default()
    };
    let p = run(&r, Tier::Mechanical, &f, Host::Steerable);
    assert_eq!(p.model.as_deref(), Some("mine"));
}

#[test]
fn routing_pick_advisory_host_is_never_steered() {
    let r = route(&["lo", "mid", "hi"]);
    let f = TaskFlags {
        pinned: Some("mine".into()),
        security: true,
        ..TaskFlags::default()
    };
    for tier in [Tier::Mechanical, Tier::Executor, Tier::Reasoning] {
        let p = run(&r, tier, &f, Host::Advisory);
        assert_eq!(p.model, None);
        assert!(p.reason.contains("advisory"));
    }
}

#[test]
fn routing_pick_empty_ladder_gives_no_override() {
    let p = run(
        &route(&[]),
        Tier::Reasoning,
        &TaskFlags::default(),
        Host::Steerable,
    );
    assert_eq!(p.model, None);
}

#[test]
fn routing_decision_record_roundtrips_and_appends() {
    let tmp = tempfile::tempdir().unwrap();
    let path = crate::state::routing_log_path_in(tmp.path());
    let id = new_decision_id().unwrap();
    assert_eq!(id.len(), 16);
    let rec = DecisionRecord {
        kind: "decision".into(),
        decision_id: id,
        ts_ms: 1_700_000_000_000,
        session: Some("sess-1".into()),
        client: Some("claude-code".into()),
        task_sha256: "abc".into(),
        task_len: 12,
        provider: Some("anthropic".into()),
        provider_source: Some(Source::ClientName),
        tier: Tier::Mechanical,
        floor: false,
        advisory: false,
        chosen_model: Some("claude-haiku-4-5".into()),
        used_model: Some("claude-sonnet-4-5".into()),
        seat: Some("work".into()),
        reason: "Mechanical tier: rung 1 of 3".into(),
        shadow: true,
        would_switch_to: None,
        would_switch_reason: None,
    };
    append_decision(&path, &rec).unwrap();
    let raw = std::fs::read_to_string(&path).unwrap();
    let parsed: DecisionRecord = serde_json::from_str(raw.trim()).unwrap();
    assert_eq!(parsed, rec);
    assert!(raw.contains("\"tier\":\"mechanical\""));
    assert!(raw.contains("\"provider_source\":\"clientname\""));
}

#[test]
fn routing_outcome_signal_trust_order_and_low_confidence() {
    let s1 = resolve_outcome(&SignalInputs {
        tests_passed: Some(true),
        build_passed: Some(false),
        user_reprompted: Some(true),
        escalated: true,
    });
    assert_eq!(
        s1,
        OutcomeSignal {
            resolved: true,
            signal: ResolvedSignal::TestsGreen,
            confidence: Confidence::High,
            low_confidence: false,
        }
    );

    let s2 = resolve_outcome(&SignalInputs {
        tests_passed: Some(false),
        build_passed: Some(true),
        user_reprompted: Some(false),
        escalated: false,
    });
    assert_eq!(
        s2,
        OutcomeSignal {
            resolved: false,
            signal: ResolvedSignal::TestsFailed,
            confidence: Confidence::High,
            low_confidence: false,
        }
    );

    let s3 = resolve_outcome(&SignalInputs {
        tests_passed: None,
        build_passed: Some(true),
        user_reprompted: Some(true),
        escalated: true,
    });
    assert_eq!(
        s3,
        OutcomeSignal {
            resolved: true,
            signal: ResolvedSignal::BuildGreen,
            confidence: Confidence::High,
            low_confidence: false,
        }
    );

    let s4 = resolve_outcome(&SignalInputs {
        tests_passed: None,
        build_passed: Some(false),
        user_reprompted: Some(false),
        escalated: false,
    });
    assert_eq!(
        s4,
        OutcomeSignal {
            resolved: false,
            signal: ResolvedSignal::BuildFailed,
            confidence: Confidence::High,
            low_confidence: false,
        }
    );

    let s5 = resolve_outcome(&SignalInputs {
        tests_passed: None,
        build_passed: None,
        user_reprompted: Some(false),
        escalated: true,
    });
    assert_eq!(
        s5,
        OutcomeSignal {
            resolved: false,
            signal: ResolvedSignal::Escalated,
            confidence: Confidence::Low,
            low_confidence: true,
        }
    );

    let s6 = resolve_outcome(&SignalInputs {
        tests_passed: None,
        build_passed: None,
        user_reprompted: Some(true),
        escalated: false,
    });
    assert_eq!(
        s6,
        OutcomeSignal {
            resolved: false,
            signal: ResolvedSignal::Reprompted,
            confidence: Confidence::Low,
            low_confidence: true,
        }
    );

    let s7 = resolve_outcome(&SignalInputs {
        tests_passed: None,
        build_passed: None,
        user_reprompted: Some(false),
        escalated: false,
    });
    assert_eq!(
        s7,
        OutcomeSignal {
            resolved: true,
            signal: ResolvedSignal::NoReprompt,
            confidence: Confidence::Low,
            low_confidence: true,
        }
    );

    let s8 = resolve_outcome(&SignalInputs::default());
    assert_eq!(
        s8,
        OutcomeSignal {
            resolved: true,
            signal: ResolvedSignal::NoEscalation,
            confidence: Confidence::Low,
            low_confidence: true,
        }
    );
}

#[test]
fn routing_outcome_billed_cost_validation() {
    let valid = BilledCost {
        billed_cost_usd: Some(0.042),
        billed_input_tokens: Some(1200),
        billed_output_tokens: Some(350),
        billed_cache_read_tokens: Some(500),
        billed_cache_write_tokens: Some(100),
        quota_burn: Some(1.5),
        quota_unit: Some("credits".into()),
    };
    assert!(valid.validate().is_ok());

    // Tokens alone never synthesize billed_cost_usd.
    let tokens_only = BilledCost {
        billed_input_tokens: Some(1000),
        billed_output_tokens: Some(500),
        ..Default::default()
    };
    assert!(tokens_only.validate().is_ok());
    assert_eq!(tokens_only.billed_cost_usd, None);

    let neg_cost = BilledCost {
        billed_cost_usd: Some(-0.01),
        ..Default::default()
    };
    assert!(neg_cost.validate().is_err());

    let nan_cost = BilledCost {
        billed_cost_usd: Some(f64::NAN),
        ..Default::default()
    };
    assert!(nan_cost.validate().is_err());

    let neg_quota = BilledCost {
        quota_burn: Some(-1.0),
        ..Default::default()
    };
    assert!(neg_quota.validate().is_err());

    let empty_unit = BilledCost {
        quota_unit: Some("   ".into()),
        ..Default::default()
    };
    assert!(empty_unit.validate().is_err());
}

#[test]
fn routing_outcome_links_to_decision_and_fails_on_unknown_id() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let id = new_decision_id().unwrap();
    let rec = DecisionRecord {
        kind: "decision".into(),
        decision_id: id.clone(),
        ts_ms: 1_700_000_000_000,
        session: Some("s1".into()),
        client: Some("claude-code".into()),
        task_sha256: "abc".into(),
        task_len: 10,
        provider: Some("anthropic".into()),
        provider_source: Some(Source::ClientName),
        tier: Tier::Mechanical,
        floor: false,
        advisory: false,
        chosen_model: Some("claude-haiku-4-5".into()),
        used_model: None,
        seat: Some("work".into()),
        reason: "Mechanical tier".into(),
        shadow: true,
        would_switch_to: None,
        would_switch_reason: None,
    };
    append_decision(&path, &rec).unwrap();

    let unknown = OutcomeRecord {
        kind: "outcome".into(),
        decision_id: "unknown-id".into(),
        ts_ms: 1_700_000_001_000,
        model_used: Some("claude-haiku-4-5".into()),
        task_class: Some("mechanical".into()),
        turns: 1,
        retries: 0,
        escalations: 0,
        escalated_to: None,
        billed: BilledCost::default(),
        cost_source: "billed".into(),
        resolved: true,
        signal: ResolvedSignal::TestsGreen,
        confidence: Confidence::High,
        low_confidence: false,
    };
    assert!(append_outcome(&path, &unknown).is_err());

    let retry_outcome = OutcomeRecord {
        decision_id: id.clone(),
        turns: 1,
        retries: 1,
        resolved: false,
        signal: ResolvedSignal::TestsFailed,
        confidence: Confidence::High,
        low_confidence: false,
        ..unknown.clone()
    };
    let resolved_outcome = OutcomeRecord {
        decision_id: id.clone(),
        ts_ms: 1_700_000_002_000,
        turns: 2,
        retries: 1,
        billed: BilledCost {
            billed_cost_usd: Some(0.015),
            ..Default::default()
        },
        resolved: true,
        signal: ResolvedSignal::TestsGreen,
        confidence: Confidence::High,
        low_confidence: false,
        ..unknown
    };
    let missing = path.with_file_name("missing.jsonl");
    assert!(append_outcome(&missing, &retry_outcome).is_err());
    assert!(!missing.exists());
    assert!(!lock_path(&missing).exists());

    append_outcome(&path, &retry_outcome).unwrap();
    append_outcome(&path, &resolved_outcome).unwrap();

    let linked = read_linked_outcomes(&path).unwrap();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].0.decision_id, id);
    assert_eq!(linked[0].1.len(), 2);
    assert_eq!(linked[0].1[0], retry_outcome);
    assert_eq!(linked[0].1[1], resolved_outcome);
    append_decision(&path, &rec).unwrap();
    let linked = read_linked_outcomes(&path).unwrap();
    assert_eq!(linked.len(), 2);
    assert!(linked.iter().all(|(_, outcomes)| outcomes.len() == 2));
}

#[test]
fn routing_decision_exists_scans_large_tail_across_utf8_window_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let target = r#"{"kind":"decision","decision_id":"tail"}"#;
    let mut prefix = r#"{"kind":"other","pad":""#.to_string();
    prefix.push_str(&"a".repeat(128));
    let utf8_start = prefix.len();
    prefix.push('é');
    prefix.push_str(r#""}"#);
    prefix.push('\n');
    prefix.push_str(&"x\n".repeat(32_000));
    let remaining_mod = (prefix.len() - (utf8_start + 1) + target.len() + 2) % 8192;
    prefix.push_str(&"p".repeat((8192 - remaining_mod) % 8192));
    prefix.push('\n');
    prefix.push_str(target);
    prefix.push('\n');
    assert!(prefix.len() > 64 * 1024);
    assert_eq!((prefix.len() - (utf8_start + 1)) % 8192, 0);
    std::fs::write(&path, prefix).unwrap();

    assert!(decision_exists(&path, "tail").unwrap());
    assert!(!decision_exists(&path, "missing").unwrap());
}

#[test]
fn detect_with_manual_provider_and_ladder() {
    let temp = tempfile::tempdir().unwrap();
    let state = temp.path();
    std::fs::write(
        state.join("routing.json"),
        r#"{"provider": "anthropic", "ladders": {"anthropic": ["haiku", "sonnet", "opus"]}}"#,
    )
    .unwrap();

    let route = detect_with(state, None, |_| None).expect("manual route");
    assert_eq!(route.provider, "anthropic");
    assert_eq!(route.source, Source::Manual);
    assert_eq!(route.ladder, vec!["haiku", "sonnet", "opus"]);
}

#[test]
fn decision_exists_and_read_linked_outcomes_skip_overlong_lines() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    {
        use std::io::Write;
        let mut f = std::fs::File::create(&path).unwrap();
        let overlong = format!(
            "{{\"kind\":\"decision\",\"decision_id\":\"overlong\",\"pad\":\"{}\"}}\n",
            "a".repeat(4 * 1024 * 1024 + 64)
        );
        f.write_all(overlong.as_bytes()).unwrap();
        let d = DecisionRecord {
            kind: "decision".into(),
            decision_id: "d-ok".into(),
            ts_ms: 1,
            session: None,
            client: None,
            task_sha256: "00".into(),
            task_len: 1,
            provider: None,
            provider_source: None,
            tier: Tier::Executor,
            floor: false,
            advisory: false,
            chosen_model: None,
            used_model: None,
            seat: None,
            reason: "test".into(),
            shadow: false,
            would_switch_to: None,
            would_switch_reason: None,
        };
        f.write_all(serde_json::to_string(&d).unwrap().as_bytes())
            .unwrap();
        f.write_all(b"\n").unwrap();
    }
    assert!(!decision_exists(&path, "overlong").unwrap());
    assert!(decision_exists(&path, "d-ok").unwrap());
    let linked = read_linked_outcomes(&path).unwrap();
    assert_eq!(linked.len(), 1);
    assert_eq!(linked[0].0.decision_id, "d-ok");
}

#[test]
fn decision_lookup_skips_parse_for_lines_without_the_id() {
    let line = br#"{"kind":"decision","decision_id":"d-abc12"}"#;
    assert!(Lookup::new("d-abc12").finder.is_some());
    assert!(Lookup::new("d-abc12").matches(line));
    assert!(!Lookup::new("d-abc1").matches(line));
    assert!(!Lookup::new("d-zzz").matches(line));
    // an id with characters JSON may escape is never pre-filtered
    let escaped = br#"{"kind":"decision","decision_id":"a\"b"}"#;
    assert!(Lookup::new("a\"b").finder.is_none() && Lookup::new("").finder.is_none());
    assert!(Lookup::new("a\"b").matches(escaped));
}

fn legacy_exists<R: Read + Seek>(src: &mut R, decision_id: &str) -> Result<bool> {
    let mut pos = src.seek(SeekFrom::End(0))?;
    let mut reversed_line = Vec::new();
    let mut oversized = false;
    let mut window = [0_u8; 8192];
    while pos > 0 {
        let start = pos.saturating_sub(window.len() as u64);
        let len = (pos - start) as usize;
        src.seek(SeekFrom::Start(start))?;
        src.read_exact(&mut window[..len])?;
        for &byte in window[..len].iter().rev() {
            if byte == b'\n' {
                if !oversized {
                    reversed_line.reverse();
                    if legacy_matches(&reversed_line, decision_id) {
                        return Ok(true);
                    }
                }
                reversed_line.clear();
                oversized = false;
            } else if !oversized {
                if reversed_line.len() >= MAX_LINE_BYTES {
                    oversized = true;
                    reversed_line.clear();
                } else {
                    reversed_line.push(byte);
                }
            }
        }
        pos = start;
    }
    if oversized {
        return Ok(false);
    }
    reversed_line.reverse();
    Ok(legacy_matches(&reversed_line, decision_id))
}

fn legacy_matches(line: &[u8], decision_id: &str) -> bool {
    if !decision_id.is_empty()
        && decision_id
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'"' && b != b'\\')
        && !legacy_contains(line, decision_id.as_bytes())
    {
        return false;
    }
    let Ok(line) = std::str::from_utf8(line) else {
        return false;
    };
    serde_json::from_str::<DecisionLookup<'_>>(line)
        .ok()
        .is_some_and(|v| v.kind == "decision" && v.decision_id == decision_id)
}

fn legacy_contains(haystack: &[u8], needle: &[u8]) -> bool {
    let Some(&first) = needle.first() else {
        return true;
    };
    let mut rest = haystack;
    while let Some(at) = rest.iter().position(|&b| b == first) {
        rest = &rest[at..];
        if rest.starts_with(needle) {
            return true;
        }
        rest = &rest[1..];
    }
    false
}

fn dec_line(id: &str) -> String {
    format!(r#"{{"kind":"decision","decision_id":"{id}"}}"#)
}

/// A decision line of exactly `n` bytes.
fn padded(id: &str, n: usize) -> String {
    let empty = format!(r#"{{"kind":"decision","decision_id":"{id}","p":""}}"#);
    format!(
        r#"{{"kind":"decision","decision_id":"{id}","p":"{}"}}"#,
        "a".repeat(n - empty.len())
    )
}

/// Scan at every chunk size and assert each run agrees with a plain split on `\n`, and the
/// production sizes agree with the scan this replaced. Returns the answer.
fn scan_all(bytes: &[u8], id: &str, max_line: usize) -> bool {
    use std::io::Cursor;
    let lookup = Lookup::new(id);
    let want = bytes
        .split(|&b| b == b'\n')
        .any(|l| l.len() <= max_line && lookup.matches(l));
    for chunk in (1..=bytes.len() + 2).chain([4096, SCAN_CHUNK_BYTES]) {
        let got = scan_for_decision(&mut Cursor::new(bytes), &lookup, chunk, max_line).unwrap();
        assert_eq!(got, want, "chunk {chunk}, id {id:?}");
    }
    assert_eq!(
        scan_for_decision(
            &mut Cursor::new(bytes),
            &lookup,
            SCAN_CHUNK_BYTES,
            MAX_LINE_BYTES
        )
        .unwrap(),
        legacy_exists(&mut Cursor::new(bytes), id).unwrap(),
        "legacy, id {id:?}"
    );
    want
}

fn decision(id: &str) -> DecisionRecord {
    DecisionRecord {
        kind: "decision".into(),
        decision_id: id.into(),
        ts_ms: 1,
        session: None,
        client: None,
        task_sha256: "00".into(),
        task_len: 1,
        provider: None,
        provider_source: None,
        tier: Tier::Executor,
        floor: false,
        advisory: false,
        chosen_model: None,
        used_model: None,
        seat: None,
        reason: "test".into(),
        shadow: false,
        would_switch_to: None,
        would_switch_reason: None,
    }
}

fn outcome(id: &str) -> OutcomeRecord {
    OutcomeRecord {
        kind: "outcome".into(),
        decision_id: id.into(),
        ts_ms: 1_700_000_001_000,
        model_used: Some("claude-haiku-4-5".into()),
        task_class: Some("mechanical".into()),
        turns: 1,
        retries: 0,
        escalations: 0,
        escalated_to: None,
        billed: BilledCost::default(),
        cost_source: "billed".into(),
        resolved: true,
        signal: ResolvedSignal::TestsGreen,
        confidence: Confidence::High,
        low_confidence: false,
    }
}

#[test]
fn routing_lookup_unknown_id() {
    let log = format!("{}\n{}\n", dec_line("d-a"), dec_line("d-b"));
    assert!(!scan_all(log.as_bytes(), "d-zzz", MAX_LINE_BYTES));
    assert!(!scan_all(log.as_bytes(), "d-", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
    assert!(!scan_all(b"", "d-a", MAX_LINE_BYTES));
    assert!(!scan_all(b"\n\n\n", "d-a", MAX_LINE_BYTES));
}

#[test]
fn routing_lookup_outcome_only_id() {
    let log = format!(
        "{}\n{{\"kind\":\"outcome\",\"decision_id\":\"only-out\"}}\n{{\"kind\":\"decision\",\"decision_id\":\"d-b\",\"session\":\"only-out\"}}\n",
        dec_line("d-a")
    );
    assert!(!scan_all(log.as_bytes(), "only-out", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
}

#[test]
fn routing_lookup_malformed_lines() {
    let log = format!(
        "{}\n{{\"kind\":\"decision\",\"decision_id\":\"cut\"\n{}\nnot json\n{{\"kind\":\"decision\",\"decision_id\":\"torn\",\"ts",
        dec_line("d-a"),
        dec_line("d-b")
    );
    assert!(!scan_all(log.as_bytes(), "cut", MAX_LINE_BYTES));
    assert!(!scan_all(log.as_bytes(), "torn", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "d-b", MAX_LINE_BYTES));
}

#[test]
fn routing_lookup_missing_trailing_newline() {
    let log = format!("\n\n{}\r\n\n{}", dec_line("d-a"), dec_line("last"));
    assert!(scan_all(log.as_bytes(), "d-a", MAX_LINE_BYTES));
    assert!(scan_all(log.as_bytes(), "last", MAX_LINE_BYTES));
    let solo = dec_line("solo");
    assert!(scan_all(solo.as_bytes(), "solo", MAX_LINE_BYTES));
}

#[test]
fn routing_lookup_oversized_lines() {
    let log1 = format!(
        "{}\n{}\n{}\n{}\n",
        dec_line("before"),
        padded("big", 65),
        padded("fits", 64),
        dec_line("after")
    );
    assert!(!scan_all(log1.as_bytes(), "big", 64));
    assert!(scan_all(log1.as_bytes(), "fits", 64));
    assert!(scan_all(log1.as_bytes(), "before", 64));
    assert!(scan_all(log1.as_bytes(), "after", 64));

    let log2 = format!(
        "{}\n{}\n{}",
        padded("big", 200),
        dec_line("mid"),
        padded("big", 65)
    );
    assert!(!scan_all(log2.as_bytes(), "big", 64));
    assert!(scan_all(log2.as_bytes(), "mid", 64));
}

#[test]
fn routing_lookup_non_utf8() {
    let mut log = Vec::new();
    log.extend_from_slice(dec_line("d-a").as_bytes());
    log.push(b'\n');
    log.extend_from_slice(b"\xff\xfe\x80\n");
    log.extend_from_slice(br#"{"kind":"decision","decision_id":"bad8","p":""#);
    log.push(0xff);
    log.extend_from_slice(b"\"}\n");
    log.extend_from_slice(r#"{"kind":"decision","decision_id":"ok8","p":"é"}"#.as_bytes());
    log.push(b'\n');
    assert!(!scan_all(&log, "bad8", MAX_LINE_BYTES));
    assert!(scan_all(&log, "ok8", MAX_LINE_BYTES));
    assert!(scan_all(&log, "d-a", MAX_LINE_BYTES));
}

#[test]
fn routing_lookup_line_and_id_straddle_the_chunk_boundary() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let target = dec_line("straddle");
    // The window boundary falls 5 bytes before the end of the target line: inside the id.
    let tail = "x\n".repeat((SCAN_CHUNK_BYTES - 6) / 2);
    assert!(tail.len() < SCAN_CHUNK_BYTES && tail.len() + 6 == SCAN_CHUNK_BYTES);
    let log = format!("{}{target}\n{tail}", "y\n".repeat(40_000));
    std::fs::write(&path, log).unwrap();
    assert!(decision_exists(&path, "straddle").unwrap());
    assert!(!decision_exists(&path, "missing").unwrap());
}

#[test]
fn routing_log_rotates_at_the_cap_and_keeps_one_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
    let cap = 3 * rec_len;

    for i in 0..3 {
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
    }
    assert_eq!(std::fs::metadata(&path).unwrap().len(), cap);
    assert!(!backup_path(&path).exists());

    append_decision_capped(&path, &decision("d-003"), cap).unwrap();
    let backup = backup_path(&path);
    assert_eq!(backup, dir.path().join("routing.jsonl.1"));
    assert_eq!(std::fs::metadata(&backup).unwrap().len(), cap);
    assert_eq!(std::fs::metadata(&path).unwrap().len(), rec_len);

    assert!(decision_exists(&path, "d-000").unwrap());
    append_outcome_capped(&path, &outcome("d-000"), cap).unwrap();
    assert!(append_outcome_capped(&path, &outcome("nope"), cap).is_err());

    let linked = read_linked_outcomes(&path).unwrap();
    let ids: Vec<&str> = linked.iter().map(|(d, _)| d.decision_id.as_str()).collect();
    assert_eq!(ids, vec!["d-000", "d-001", "d-002", "d-003"]);
    assert_eq!(linked[0].1, vec![outcome("d-000")]);

    let mut i = 4_u32;
    while decision_exists(&path, "d-000").unwrap() {
        assert!(i < 16, "d-000 should be evicted by the second rotation");
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
        i += 1;
    }

    assert!(append_outcome_capped(&path, &outcome("d-000"), cap).is_err());
    assert!(decision_exists(&path, "d-003").unwrap());
    let total = std::fs::metadata(&path).unwrap().len() + std::fs::metadata(&backup).unwrap().len();
    assert!(total <= 2 * (cap + rec_len));
    let linked = read_linked_outcomes(&path).unwrap();
    assert!(linked.iter().all(|(d, _)| d.decision_id != "d-000"));
    let mut names: Vec<String> = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec!["routing.jsonl", "routing.jsonl.1", "routing.jsonl.lock"]
    );
}

#[test]
fn routing_outcome_rotates_a_full_log_after_finding_its_decision() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
    let cap = 3 * rec_len;
    for i in 0..3 {
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
    }
    append_outcome_capped(&path, &outcome("d-002"), cap).unwrap();
    let live = std::fs::read_to_string(&path).unwrap();
    assert_eq!(live.lines().count(), 1);
    let linked = read_linked_outcomes(&path).unwrap();
    assert_eq!(linked[2].1, vec![outcome("d-002")]);
}

#[test]
fn routing_rotation_tolerates_open_reader_handles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
    let cap = 3 * rec_len;
    for i in 0..3 {
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
    }
    let _reader_live = File::open(&path).unwrap();
    append_decision_capped(&path, &decision("d-003"), cap).unwrap();
    let backup = backup_path(&path);
    assert!(backup.exists());

    for i in 4..7 {
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
    }
    let _reader_backup = File::open(&backup).unwrap();
    append_decision_capped(&path, &decision("d-late"), cap).unwrap();
    assert!(decision_exists(&path, "d-late").unwrap());
}

#[cfg(unix)]
#[test]
fn routing_rotation_refuses_a_linked_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    let rec_len = serde_json::to_vec(&decision("d-000")).unwrap().len() as u64 + 1;
    let cap = 3 * rec_len;
    for i in 0..3 {
        append_decision_capped(&path, &decision(&format!("d-{i:03}")), cap).unwrap();
    }
    let target = dir.path().join("victim");
    std::fs::write(&target, "keep").unwrap();
    std::os::unix::fs::symlink(&target, backup_path(&path)).unwrap();

    assert!(append_decision_capped(&path, &decision("d-003"), cap).is_err());
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "keep");
    assert!(decision_exists(&path, "d-000").is_err());
    assert!(read_linked_outcomes(&path).is_err());
}

#[test]
fn routing_lookup_on_a_missing_log_creates_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("absent.jsonl");
    assert!(!decision_exists(&path, "d-000").unwrap());
    assert!(read_linked_outcomes(&path).unwrap().is_empty());
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn routing_lookup_bench_100mb_unknown_id() {
    if std::env::var_os("FOOTNOTE_ROUTING_BENCH").is_none() {
        return;
    }
    use std::io::Write;
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    {
        let mut f = std::io::BufWriter::new(File::create(&path).unwrap());
        let mut line = serde_json::to_vec(&decision("d-0000000000000000")).unwrap();
        line.push(b'\n');
        let target_bytes = 100 * 1024 * 1024;
        let mut written = 0usize;
        while written < target_bytes {
            f.write_all(&line).unwrap();
            written += line.len();
        }
        f.flush().unwrap();
    }

    let mut file = File::open(&path).unwrap();
    let mut best_old = Duration::MAX;
    for _ in 0..3 {
        let t0 = Instant::now();
        assert!(!legacy_exists(&mut file, "unknown-decision-id").unwrap());
        best_old = best_old.min(t0.elapsed());
    }

    let lookup = Lookup::new("unknown-decision-id");
    let mut best_new = Duration::MAX;
    for _ in 0..3 {
        let t0 = Instant::now();
        assert!(!scan_for_decision(&mut file, &lookup, SCAN_CHUNK_BYTES, MAX_LINE_BYTES).unwrap());
        best_new = best_new.min(t0.elapsed());
    }

    let speedup = best_old.as_secs_f64() / best_new.as_secs_f64();
    println!(
        "100 MB unknown-id lookup: legacy={:.2}ms new={:.2}ms speedup={:.1}x",
        best_old.as_secs_f64() * 1000.0,
        best_new.as_secs_f64() * 1000.0,
        speedup
    );
    assert!(
        speedup >= 5.0,
        "expected >= 5x speedup, got {speedup:.2}x (legacy={best_old:?}, new={best_new:?})"
    );
}

#[test]
fn rotation_rechecks_links_under_the_lock() {
    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("target.jsonl");
    std::fs::write(&target, "x".repeat(64)).unwrap();
    let log = dir.path().join("routing.jsonl");
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&target, &log).is_ok();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&target, &log).is_ok();
    if !linked {
        return; // no symlink right (Windows without elevation or developer mode)
    }
    // The log became a link after the pre-lock walk: `metadata` would follow it and the rename would move the link.
    let lock = lock_log(&log, LockMode::Exclusive).unwrap();
    let err = rotate_if_full(&log, 1, &lock)
        .expect_err("a link swapped in after the pre-lock walk must be refused");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
    assert!(!backup_path(&log).exists(), "nothing may be renamed");
}

#[test]
fn read_estimator_does_not_cache_an_absent_log() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    assert_eq!(read_estimator(&path).unwrap().stats("bugfix", "m"), None);
    assert!(
        ESTIMATOR_CACHE.get(&path, |_| Some(())).is_none(),
        "an estimator read from a missing log must not be cached under (missing, missing)"
    );
    assert!(
        !lock_path(&path).exists(),
        "a lookup on a missing log leaves nothing behind"
    );
}

#[test]
fn routing_estimator_reads_the_log_and_skips_unattributable_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("routing.jsonl");
    assert_eq!(read_estimator(&path).unwrap().stats("bugfix", "m"), None);
    let add = |i: usize, model: Option<&str>, class: Option<&str>, cost: Option<f64>, ok| {
        let id = format!("d-{i}");
        append_decision(&path, &decision(&id)).unwrap();
        let mut o = outcome(&id);
        o.model_used = model.map(Into::into);
        o.task_class = class.map(Into::into);
        o.billed.billed_cost_usd = cost;
        o.resolved = ok;
        append_outcome(&path, &o).unwrap();
    };
    for i in 0..20 {
        add(i, Some("cheap"), Some("bugfix"), Some(0.2), i % 4 == 0); // 25%: $0.80 per resolved
        add(100 + i, Some("strong"), Some("bugfix"), Some(0.5), true); // $0.50 per resolved
    }
    add(200, None, Some("bugfix"), Some(0.5), true);
    add(201, Some("strong"), None, Some(0.5), true);
    add(202, Some("strong"), Some("bugfix"), None, true);
    let est = read_estimator(&path).unwrap();
    let strong = est.stats("bugfix", "strong").unwrap();
    assert_eq!(strong.samples, 20);
    let cheap = est.stats("bugfix", "cheap").unwrap();
    assert_eq!((cheap.samples, cheap.resolved), (20, 5));

    let route = Route {
        provider: "p".into(),
        source: Source::Manual,
        ladder: vec!["cheap".into(), "strong".into()],
    };
    let flags = TaskFlags::default();
    let req = |tier| PickRequest {
        route: &route,
        tier,
        flags: &flags,
        host: Host::Steerable,
        seat: None,
    };
    let d = pick_with_estimator(&req(Tier::Mechanical), Some("bugfix"), &est);
    assert_eq!(
        (d.basis, d.pick.model.as_deref()),
        (Basis::Estimator, Some("strong"))
    );
    let d = pick_with_estimator(&req(Tier::Mechanical), Some("other"), &est);
    assert_eq!(d.pick, pick(&req(Tier::Mechanical)));
}

#[test]
fn estimator_shadow_flag_defaults_off_and_honors_env_then_settings() {
    let dir = tempfile::tempdir().unwrap();
    let none_env = |_: &str| None;
    assert!(!estimator_shadow_enabled(Some(dir.path()), none_env));
    assert!(!estimator_shadow_enabled(None, none_env));

    std::fs::write(
        dir.path().join("routing.json"),
        r#"{"estimator_shadow": true}"#,
    )
    .unwrap();
    assert!(estimator_shadow_enabled(Some(dir.path()), none_env));
    assert!(!estimator_shadow_enabled(Some(dir.path()), |k| {
        (k == "FOOTNOTE_ROUTING_ESTIMATOR_SHADOW").then(|| "0".into())
    }));
    assert!(estimator_shadow_enabled(None, |k| {
        (k == "FOOTNOTE_ROUTING_ESTIMATOR_SHADOW").then(|| "1".into())
    }));
}

#[test]
fn advisory_only_and_host_for_fail_closed_on_corrupt_settings() {
    let bad = state_with("not json");
    assert!(advisory_only(bad.path(), "anthropic"));
    assert_eq!(host_for(Some(bad.path()), "anthropic"), Host::Advisory);
}

#[test]
fn provider_casing_normalizes_for_ladder_resolve_route_and_advisory_only() {
    let dir = state_with(
        r#"{
            "provider": "Google",
            "ladders": {"google": ["g-lo", "g-hi"]},
            "providers": {"google": {"advisory_only": true}}
        }"#,
    );
    assert_eq!(ladder(dir.path(), "Google"), ["g-lo", "g-hi"]);
    assert!(advisory_only(dir.path(), "Google"));
    assert_eq!(host_for(Some(dir.path()), "Google"), Host::Advisory);
    assert_eq!(host_for(None, "Google"), Host::Advisory);

    let explicit = resolve_route(Some(dir.path()), None, Some("Google"), no_env).unwrap();
    assert_eq!(explicit.provider, "google");
    assert_eq!(explicit.ladder, ["g-lo", "g-hi"]);

    let builtin_google = resolve_route(None, None, Some("Google"), no_env).unwrap();
    assert_eq!(builtin_google.provider, "google");
    assert!(builtin_google.ladder.is_empty());

    let builtin_anthropic = resolve_route(None, None, Some("Anthropic"), no_env).unwrap();
    assert_eq!(builtin_anthropic.provider, "anthropic");
    assert_eq!(builtin_anthropic.ladder.len(), 3);

    let detected = detect_with(dir.path(), Some("mystery"), no_env).unwrap();
    assert_eq!(detected.provider, "google");
    assert_eq!(detected.source, Source::Manual);
    assert_eq!(detected.ladder, ["g-lo", "g-hi"]);
}

#[test]
fn advisory_only_and_estimator_shadow_fail_closed_on_policy_error_and_honor_locks() {
    let empty = || Ok(serde_json::Map::new());
    let policy_err = || -> Result<serde_json::Map<String, Value>> { bail!("broken policy") };
    let settings_ok = || Ok(std::sync::Arc::new(serde_json::json!({})));
    let settings_err = || -> Result<std::sync::Arc<Value>> { bail!("broken routing.json") };

    // advisory_only fails closed on policy error and on settings error, and honors policy lock.
    assert!(advisory_only_from(policy_err(), settings_ok, "anthropic"));
    assert!(advisory_only_from(empty(), settings_err, "anthropic"));
    let mut locked_adv = serde_json::Map::new();
    locked_adv.insert(
        "routing.advisory_only".into(),
        serde_json::json!({"value": true}),
    );
    assert!(advisory_only_from(
        Ok(locked_adv),
        settings_err,
        "anthropic"
    ));
    assert!(!advisory_only_from(empty(), settings_ok, "anthropic"));

    // estimator_shadow_enabled checks policy BEFORE env and fails closed on policy error.
    assert!(!estimator_shadow_enabled_from(
        policy_err(),
        Some("1"),
        || true
    ));
    let mut locked_false = serde_json::Map::new();
    locked_false.insert(
        "routing.estimator_shadow".into(),
        serde_json::json!({"value": false}),
    );
    assert!(!estimator_shadow_enabled_from(
        Ok(locked_false),
        Some("1"),
        || true
    ));
    let mut locked_true = serde_json::Map::new();
    locked_true.insert(
        "routing.estimator_shadow".into(),
        serde_json::json!({"value": true}),
    );
    assert!(estimator_shadow_enabled_from(
        Ok(locked_true),
        Some("0"),
        || false
    ));
    let mut locked_bad = serde_json::Map::new();
    locked_bad.insert(
        "routing.estimator_shadow".into(),
        serde_json::json!({"value": "yes"}),
    );
    assert!(!estimator_shadow_enabled_from(
        Ok(locked_bad),
        Some("1"),
        || true
    ));
    assert!(estimator_shadow_enabled_from(empty(), Some("1"), || false));
    assert!(!estimator_shadow_enabled_from(empty(), Some("0"), || true));
}

#[test]
fn ladder_and_detect_with_preserve_policy_locks_and_fail_closed_on_policy_error() {
    let policy_err = || -> Result<serde_json::Map<String, Value>> { bail!("broken policy") };
    let settings_ok = || {
        Ok(std::sync::Arc::new(serde_json::json!({
            "ladders": {"google": ["user-lo"]}
        })))
    };
    let settings_err = || -> Result<std::sync::Arc<Value>> { bail!("broken routing.json") };

    // Policy errors fail closed: no user ladder, no detected route.
    assert!(ladder_from(policy_err(), settings_ok, "google").is_empty());
    assert!(detect_with_from(policy_err(), settings_ok, Some("claude-code"), no_env).is_none());

    // Policy locks survive a broken user routing.json, including mixed-case provider names.
    let mut locked = serde_json::Map::new();
    locked.insert(
        "routing.provider".into(),
        serde_json::json!({"value": "Google"}),
    );
    locked.insert(
        "routing.ladders".into(),
        serde_json::json!({"value": {"google": ["pol-lo", "pol-hi"]}}),
    );
    assert_eq!(
        ladder_from(Ok(locked.clone()), settings_err, "Google"),
        ["pol-lo", "pol-hi"]
    );
    let route = detect_with_from(Ok(locked), settings_err, Some("mystery"), no_env).unwrap();
    assert_eq!(route.provider, "google");
    assert_eq!(route.source, Source::Manual);
    assert_eq!(route.ladder, ["pol-lo", "pol-hi"]);

    // Mixed-case "AUTO" policy lock stays treated as unset.
    let mut locked_auto = serde_json::Map::new();
    locked_auto.insert(
        "routing.provider".into(),
        serde_json::json!({"value": "AUTO"}),
    );
    assert!(detect_with_from(Ok(locked_auto), settings_err, Some("mystery"), no_env).is_none());
}

#[test]
fn open_generation_rejects_links_and_non_regular_files() {
    use super::log::open_generation;
    let dir = tempfile::tempdir().unwrap();
    assert!(
        open_generation(&dir.path().join("missing.jsonl"))
            .unwrap()
            .is_none()
    );

    let subdir = dir.path().join("subdir");
    std::fs::create_dir(&subdir).unwrap();
    assert!(
        open_generation(&subdir).is_err(),
        "open_generation must reject a directory"
    );

    let real_dir = dir.path().join("real");
    std::fs::create_dir(&real_dir).unwrap();
    let real_log = real_dir.join("routing.jsonl");
    std::fs::write(&real_log, "").unwrap();
    assert!(open_generation(&real_log).unwrap().is_some());

    let link_dir = dir.path().join("linked");
    #[cfg(windows)]
    let dir_linked = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&link_dir)
        .arg(&real_dir)
        .output()
        .is_ok_and(|o| o.status.success());
    #[cfg(unix)]
    let dir_linked = std::os::unix::fs::symlink(&real_dir, &link_dir).is_ok();
    assert!(dir_linked, "could not create a directory link");
    let err = open_generation(&link_dir.join("routing.jsonl"))
        .expect_err("open_generation must reject symlinked/junction parent");
    assert!(
        format!("{err:#}").contains("symlinks/reparse points"),
        "{err:#}"
    );
    #[cfg(windows)]
    let _ = std::fs::remove_dir(&link_dir);
    #[cfg(unix)]
    let _ = std::fs::remove_file(&link_dir);

    let sym_log = dir.path().join("sym.jsonl");
    #[cfg(unix)]
    let file_linked = std::os::unix::fs::symlink(&real_log, &sym_log).is_ok();
    #[cfg(windows)]
    let file_linked = std::os::windows::fs::symlink_file(&real_log, &sym_log).is_ok();
    #[cfg(unix)]
    assert!(file_linked, "Unix must support creating file symlinks");
    if file_linked {
        let err =
            open_generation(&sym_log).expect_err("open_generation must reject a file symlink");
        assert!(
            format!("{err:#}").contains("symlinks/reparse points"),
            "{err:#}"
        );
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let fifo = dir.path().join("pipe");
        let c_fifo = CString::new(fifo.as_os_str().as_bytes()).unwrap();
        // SAFETY: `c_fifo` is a valid NUL-terminated path inside our tempdir.
        assert_eq!(unsafe { libc::mkfifo(c_fifo.as_ptr(), 0o644) }, 0);
        assert!(
            open_generation(&fifo).is_err(),
            "open_generation must reject a FIFO"
        );
    }
}
