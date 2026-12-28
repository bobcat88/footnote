use crate::usage::activity::{
    ActivityRules, MAX_META_LABELS, SessionMeta, branch_matches, cwd_matches, label_matches,
};
use crate::usage::delta::{
    FORMAT, FileState, Index, LAYOUT, Manifest, RETENTION_DAYS, Shard, is_shard_filename,
    read_delta, read_file, read_file_delta, read_zstd_session, shard_filename, shard_path,
};
use crate::usage::gain::{
    MISSED_INDEX_MAX_BYTES, MissedCall, MissedEvent, MissedFileState, lean_ledger_from_lines,
    missed_line_typed, missed_line_value, missed_with_sources, read_missed_index, scan_missed_line,
};
use crate::usage::missed::MISSED_FORMAT;
use crate::usage::parsers::{
    Parse, antigravity_line, claude_line, claude_reply_value, codex_line, dsh_line,
};
use crate::usage::pricing::{
    LiteLlmCache, PRICES, Tokens, bundled_litellm, fetch_prices_from, litellm_price_lookup, p,
    price, request, validate_prices_url, write_litellm_cache,
};
use crate::usage::report::{limits, session, usage_with_sources};
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::path::Path;

#[test]
fn compressed_sessions_respect_the_decoded_size_limit() {
    let input = b"one synthetic session record";
    let compressed = zstd::encode_all(input.as_slice(), 0).unwrap();
    let len = input.len() as u64;
    assert!(read_zstd_session(compressed.as_slice(), len - 1).is_err());
    assert_eq!(
        read_zstd_session(compressed.as_slice(), len).unwrap(),
        input
    );
}

#[test]
fn compressed_sessions_count_the_same_records_as_plain_sessions() {
    let input = concat!(
        r#"{"type":"assistant/message","time":1792964444792,"data":{"message":{"source":{"model":"deepseek-flash"}},"usage":{"inputTokens":15,"outputTokens":4}}}"#,
        "\n"
    );
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("session.jsonl");
    let compressed = dir.path().join("session.jsonl.zstd");
    std::fs::write(&plain, input).unwrap();
    std::fs::write(&compressed, zstd::encode_all(input.as_bytes(), 0).unwrap()).unwrap();

    let summarize = |path: &Path| {
        let mut state = FileState::default();
        read_file(path, "deepseek-harness", dsh_line, &mut state).unwrap();
        assert_eq!(state.rows.len(), 1);
        serde_json::to_value(state.rows).unwrap()
    };
    assert_eq!(summarize(&compressed), summarize(&plain));
}

/// Every shape `claude_line` may meet, valid or not: the typed reader with its `Value` fallback must give what the
/// `Value` reader alone gives (#253).
#[test]
fn claude_typed_reader_matches_the_value_reader_on_odd_lines() {
    let ok = |extra: &str| {
        format!(
            r#"{{"type":"assistant","requestId":"r1","timestamp":"2026-11-02T10:00:00Z","message":{{"id":"m1","model":"claude-opus-4-5","content":[{{"type":"text","text":"héllo \"usage\" ✓ 😀 é ✓"}}],"usage":{{"input_tokens":10,"output_tokens":5,"cache_creation_input_tokens":7,"cache_read_input_tokens":3{extra}}}}}}}"#
        )
    };
    let lines = [
        ok(r#","cache_creation":{"ephemeral_1h_input_tokens":4}"#),
        ok(""),
        ok(r#","cache_creation":null"#),
        ok(r#","cache_creation":{"ephemeral_1h_input_tokens":"4"}"#),
        ok(r#","input_tokens":99"#), // repeated key: the last one wins
        ok(r#","unknown":{"a":[1,{"b":null}]}"#),
        r#"{"type":"assistant","requestId":5,"timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":-1,"output_tokens":2.5,"cache_read_input_tokens":"9"}}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":null}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":[]}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5"}}"#.into(),
        r#"{"type":"assistant","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"<synthetic>","usage":{"input_tokens":1}}}"#.into(),
        r#"{"type":"user","timestamp":"2026-11-02T10:00:00Z","message":{"id":"m","model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":{"id":7,"model":"claude-opus-4-5","usage":{"input_tokens":1}}}"#.into(),
        r#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","message":"usage"}"#.into(),
        r#"["usage"]"#.into(),
        r#"{"type":"assistant","message":{"usage":{"input_tokens":1"#.into(), // cut off
        r#"not json "usage""#.into(),
        String::new(),
    ];
    let summarize = |r: Option<(String, String, Tokens)>| {
        r.map(|(d, m, t)| (d, m, serde_json::to_value(t).unwrap()))
    };
    for line in &lines {
        let (mut a, mut b) = (FileState::default(), FileState::default());
        let got = summarize(claude_line(line.as_bytes(), &mut a));
        // The reference: the `Value` reader alone, through the same bookkeeping.
        let want = claude_reply_value(line.as_bytes()).and_then(|r| {
            if b.recent.contains(&r.key) {
                return None;
            }
            b.recent.push_back(r.key);
            let ts = r.timestamp?;
            Some((
                ts.get(..10)?.to_string(),
                r.model.clone(),
                request(&r.model, r.tokens),
            ))
        });
        assert_eq!(got, summarize(want), "line: {line}");
        assert_eq!(a.recent, b.recent, "line: {line}");
    }
    // Spot values, so the table above cannot pass by both sides being None.
    let mut st = FileState::default();
    let (d, m, t) = claude_line(lines[0].as_bytes(), &mut st).unwrap();
    assert_eq!((d.as_str(), m.as_str()), ("2026-11-02", "claude-opus-4-5"));
    assert_eq!(
        (
            t.input,
            t.output,
            t.cache_read,
            t.cache_write_1h,
            t.cache_write_5m
        ),
        (10, 5, 3, 4, 3)
    );
    assert!(
        claude_line(lines[0].as_bytes(), &mut st).is_none(),
        "same message and request id"
    );
}

#[test]
fn claude_rate_limit_lines_record_the_limit_and_no_tokens() {
    let line = br#"{"type":"assistant","timestamp":"2026-11-02T10:00:00Z","apiErrorParams":{"rate_limit_info":{"rateLimitType":"five_hour","resetsAt":1793000000}},"message":{"usage":{"input_tokens":1}}}"#;
    let mut st = FileState::default();
    assert!(claude_line(line, &mut st).is_none());
    assert_eq!(st.limits.len(), 1);
}

#[test]
fn deepseek_harness_replies_are_counted_with_their_cache_reads_apart() {
    let line = br#"{"type":"assistant/message","time":1792964444792,"data":{"message":{"source":{"model":"deepseek-flash"}},"usage":{"cacheReadTokens":8576,"cacheWriteTokens":0,"inputTokens":4081,"outputTokens":136,"totalTokens":12793}}}"#;
    let (date, model, t) = dsh_line(line, &mut FileState::default()).unwrap();
    assert_eq!(
        (date.as_str(), model.as_str()),
        ("2026-10-25", "deepseek-flash")
    );
    assert_eq!(
        (
            t.input,
            t.output,
            t.cache_read,
            t.requests,
            t.unpriced_requests
        ),
        (4081, 136, 8576, 1, 0)
    );
    let approx = |a: f64, b: f64| (a - b).abs() < 1e-9;
    assert!(approx(t.cost_input, 4081.0 * 0.30 / 1e6));
    assert!(approx(t.cost_cache_read, 8576.0 * 0.006 / 1e6));
    assert!(approx(t.cost_output, 136.0 * 1.20 / 1e6));
    assert!(approx(
        t.api_price_usd,
        (4081.0 * 0.30 + 8576.0 * 0.006 + 136.0 * 1.20) / 1e6
    ));
    let user =
        br#"{"type":"user/message","time":1792964444792,"data":{"usage":{"inputTokens":1}}}"#;
    assert!(dsh_line(user, &mut FileState::default()).is_none());
}

#[test]
fn antigravity_planner_responses_are_counted_with_cache_reads_apart() {
    let line = br#"{"step_index":9,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-21T10:52:29Z","model":"gemini-4-neon-medium","input_tokens":10000,"cache_read_tokens":40000,"output_tokens":500}"#;
    let (date, model, t) = antigravity_line(line, &mut FileState::default()).unwrap();
    assert_eq!(
        (date.as_str(), model.as_str()),
        ("2026-11-21", "gemini-4-neon-medium")
    );
    assert_eq!(
        (
            t.input,
            t.output,
            t.cache_read,
            t.requests,
            t.unpriced_requests
        ),
        (10_000, 500, 40_000, 1, 0)
    );
    let approx = |a: f64, b: f64| (a - b).abs() < 1e-9;
    // gemini-4-neon: $3.00 input, $0.15 cache read, $15.00 output per million.
    assert!(approx(t.cost_input, 10_000.0 * 3.00 / 1e6));
    assert!(approx(t.cost_cache_read, 40_000.0 * 0.15 / 1e6));
    assert!(approx(t.cost_output, 500.0 * 15.00 / 1e6));
    assert!(approx(
        t.api_price_usd,
        (10_000.0 * 3.00 + 40_000.0 * 0.15 + 500.0 * 15.00) / 1e6
    ));
    let user =
        br#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-21T10:52:13Z"}"#;
    assert!(antigravity_line(user, &mut FileState::default()).is_none());
}

#[test]
fn limits_keep_the_newest_per_window_and_drop_reset_ones() {
    let mut st = FileState::default();
    let codex = |t: &str, used: f64| {
        format!(
            r#"{{"timestamp":"{t}","type":"event_msg","payload":{{"type":"token_count","rate_limits":{{"primary":{{"used_percent":{used},"window_minutes":300,"resets_at":2000}},"secondary":{{"used_percent":85.0,"window_minutes":10080,"resets_at":900}}}}}}}}"#
        )
    };
    // Newer line first: the older one must not overwrite it.
    assert!(codex_line(codex("1970-01-01T00:10:00Z", 8.0).as_bytes(), &mut st).is_none());
    assert!(codex_line(codex("1970-01-01T00:05:00Z", 3.0).as_bytes(), &mut st).is_none());
    let claude = br#"{"type":"assistant","timestamp":"1970-01-01T00:01:40Z","apiError":"usage_limit_reached","apiErrorParams":{"rate_limit_info":{"status":"rejected","resetsAt":1500,"rateLimitType":"five_hour"}}}"#;
    assert!(claude_line(claude, &mut st).is_none());
    let index = Index {
        files: BTreeMap::from([("a".into(), st)]),
        ..Default::default()
    };
    let current = limits(&index, 1000)["current"].as_array().unwrap().clone();
    // The weekly Codex window reset at 900, before now (1000): dropped.
    let got: Vec<_> = current
        .iter()
        .map(|l| {
            (
                l["agent"].as_str().unwrap(),
                l["window"].as_str().unwrap(),
                l["used_percent"].as_f64().unwrap(),
            )
        })
        .collect();
    assert_eq!(got, [("claude-code", "5h", 100.0), ("codex", "5h", 8.0)]);
    assert_eq!(current[1]["resets_in_minutes"], 17);
}

#[test]
fn lean_savings_separate_shell_mcp_and_track_retrieve_misses() {
    // 2026-11-10T00:00:00Z = 1794268800_000, 2026-11-16T12:00:00Z = 1794830400_000
    let lines = [
        json!({"t": 1_794_268_800_000_i64, "tool": "run", "family": "git", "before": 1000, "after": 200, "stored": true}).to_string(),
        json!({"t": 1_794_830_400_000_i64, "tool": "run", "family": "cargo-test", "before": 4000, "after": 800, "stored": true}).to_string(),
        json!({"t": 1_794_830_405_000_i64, "tool": "run", "family": "search", "before": 1000, "after": 800, "stored": true}).to_string(),
        json!({"t": 1_794_830_410_000_i64, "tool": "output", "handle": "h-abc", "miss": true, "before": 0, "after": 120}).to_string(),
        json!({"t": 1_794_830_420_000_i64, "tool": "footnote_recall", "before": 2000, "after": 1200}).to_string(),
    ];
    let r = lean_ledger_from_lines(lines.iter().map(String::as_str), "2026-11-16");
    assert_eq!(r["shell"]["commands"], 2);
    assert_eq!(r["shell"]["before_bytes"], 5000);
    assert_eq!(r["shell"]["after_bytes"], 1720);
    assert_eq!(r["shell"]["saved_bytes"], 3280);
    assert_eq!(r["shell"]["handles_stored"], 2);
    assert_eq!(r["shell"]["handles_retrieved"], 1);
    assert_eq!(r["shell"]["miss_rate"], 0.5);
    assert_eq!(r["footnote"]["calls"], 1);
    assert_eq!(r["footnote"]["saved_bytes"], 800);
    assert_eq!(r["total_saved_bytes"], 4080);
    assert_eq!(r["total_saved_tokens_estimate"], 1020);
}

#[test]
fn lean_ledger_buckets_sum_to_total_with_expanding_call_and_retrieved_output() {
    let lines = [
        // Day 1: saved 600
        json!({"t": 1_794_830_400_000_i64, "tool": "run", "family": "cargo-test", "before": 1000, "after": 400, "stored": true}).to_string(),
        // Day 1: retrieved handle output subtracts 120 from net savings
        json!({"t": 1_794_830_410_000_i64, "tool": "output", "handle": "h-abc", "miss": true, "before": 0, "after": 120}).to_string(),
        // Day 2: expanding call (after > before), net -200
        json!({"t": 1_794_916_800_000_i64, "tool": "run", "family": "search", "before": 100, "after": 300, "stored": false}).to_string(),
    ];
    let r = lean_ledger_from_lines(lines.iter().map(String::as_str), "2026-11-16");
    let total_shell = r["shell"]["saved_bytes"].as_i64().unwrap();
    assert_eq!(total_shell, 280); // (1000 - 400) - 120 + (100 - 300) = 280
    assert_eq!(r["total_saved_bytes"].as_i64().unwrap(), 280);

    let day_sum: i64 = r["shell"]["by_day"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d["saved_bytes"].as_i64().unwrap())
        .sum();
    let fam_sum: i64 = r["shell"]["by_family"]
        .as_array()
        .unwrap()
        .iter()
        .map(|f| f["saved_bytes"].as_i64().unwrap())
        .sum();
    assert_eq!(day_sum, total_shell);
    assert_eq!(fam_sum, total_shell);
    assert_eq!(
        r["shell"]["by_day"][1]["saved_bytes"].as_i64().unwrap(),
        -200
    );
    let search_fam = r["shell"]["by_family"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["family"] == "search")
        .unwrap();
    assert_eq!(search_fam["saved_bytes"].as_i64().unwrap(), -200);
}

#[test]
fn claude_reply_typed_parses_line_without_optional_metadata() {
    let line = json!({
        "type": "assistant",
        "timestamp": "2026-12-28T10:00:00Z",
        "requestId": "req-1",
        "message": {
            "id": "msg-1",
            "model": "claude-sonnet-4-6",
            "usage": {
                "input_tokens": 120,
                "output_tokens": 45,
                "cache_read_input_tokens": 5000
            }
        }
    })
    .to_string();
    let mut st = FileState::default();
    let (reply, parsed) = super::parsers::claude_reply_typed(line.as_bytes(), &mut st);
    assert!(
        parsed,
        "expected real Claude JSONL line without agentType/subagent to take typed fast path"
    );
    let reply = reply.expect("expected reply");
    assert_eq!(reply.model, "claude-sonnet-4-6");
    assert_eq!(reply.tokens.input, 120);
    assert_eq!(reply.tokens.output, 45);
    assert_eq!(reply.tokens.cache_read, 5000);
    assert_eq!(reply.tokens.cache_write_5m, 0);
    assert_eq!(reply.tokens.cache_write_1h, 0);
}

#[test]
fn ledger_rows_read_like_values_and_skip_non_objects() {
    let lines = [
        r#"[1794830400000, "run"]"#,
        "not json",
        r#"{"t": 1794830400000.5, "tool": "run", "before": 9, "after": 1}"#,
        r#"{"t": 1794830400000, "tool": "run", "before": "x", "after": 5, "extra": {"a": [1, 2]}}"#,
        r#"  {"t": 1794830401000, "tool": "output", "miss": "yes"}"#,
        r#"{"t": 1794268800000, "tool": "run", "before": 100, "after": 1}"#,
    ];
    let r = lean_ledger_from_lines(lines, "2026-11-16");
    assert_eq!(r["shell"]["commands"], 1);
    assert_eq!(r["shell"]["before_bytes"], 0);
    assert_eq!(r["shell"]["after_bytes"], 5);
    // a non-boolean `miss` counts as a miss, as before
    assert_eq!(r["shell"]["handles_retrieved"], 1);
}

#[test]
fn prices_pick_the_longest_prefix_and_the_long_context_tier() {
    assert_eq!(price("claude-sonnet-5-5").unwrap().0, "claude-sonnet-5-5");
    assert_eq!(price("claude-sonnet-5").unwrap().0, "claude-sonnet-5");
    assert_eq!(
        price("claude-sonnet-4-5-20250929").unwrap().0,
        "claude-sonnet-4"
    );
    assert_eq!(
        price("gemini-pro-orchestrator-neon").unwrap().0,
        "gemini-pro-orchestrator-neon"
    );
    assert_eq!(
        price("gemini-flash-worker-agy").unwrap().0,
        "gemini-flash-worker-agy"
    );
    assert_eq!(
        price("gemini-pro-orchestrator").unwrap().0,
        "gemini-pro-orchestrator"
    );
    assert!(price("some-new-model").is_none());
    let t = |input| Tokens {
        input,
        output: 0,
        ..Default::default()
    };
    // Haiku 5.5: $0.10 per million up to 100k prompt tokens, $0.50 above.
    let usd = |m: &str, n| request(m, t(n)).api_price_usd;
    assert!((usd("claude-haiku-5-5", 100_000) - 0.01).abs() < 1e-9);
    assert!((usd("claude-haiku-5-5", 200_000) - 0.10).abs() < 1e-9);
    assert_eq!(request("some-new-model", t(1)).unpriced_requests, 1);

    let sample = Tokens {
        input: 100_000,
        cache_read: 400_000,
        output: 10_000,
        ..Default::default()
    };
    for (alias, base) in [
        ("gemini-pro-orchestrator-neon", "gemini-4-neon"),
        ("gemini-flash-worker-agy", "gemini-4-hydrogen"),
        ("gemini-pro-orchestrator", "gemini-4-argon"),
        ("gemini-helium", "gemini-4-hydrogen"),
        ("gemini-helium-medium", "gemini-4-hydrogen"),
        ("gemini-4-helium", "gemini-4-hydrogen"),
    ] {
        let got = request(alias, sample);
        let want = request(base, sample);
        assert_eq!(got.unpriced_requests, 0);
        assert!((got.api_price_usd - want.api_price_usd).abs() < 1e-9);
    }
}

#[test]
fn fixed_overhead_is_the_first_prompt_and_its_share_of_cache_reads() {
    let line = |id: &str, read: u64, write: u64| {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","requestId":"{id}","message":{{"id":"{id}","model":"claude-sonnet-5-5","usage":{{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":{read},"cache_creation_input_tokens":{write}}}}}}}"#
        )
    };
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("s.jsonl");
    // First prompt 1,000 (5 + 0 + 995); two later turns each re-read 1,000 and 1,100.
    std::fs::write(
        &f,
        [line("a", 0, 995), line("b", 1000, 100), line("c", 1100, 50)]
            .map(|l| l + "\n")
            .concat(),
    )
    .unwrap();
    let v = session(&f).unwrap();
    assert_eq!(v["fixed_overhead"]["first_prompt_tokens"], 1000);
    // 1000 x 2 later requests / 2100 cache reads.
    assert_eq!(v["fixed_overhead"]["share_of_cache_reads_at_least"], 0.952);
}

#[test]
fn zstd_session_streams_and_computes_fixed_overhead_parity() {
    let line = |id: &str, read: u64, write: u64| {
        format!(
            r#"{{"type":"assistant","timestamp":"2026-11-19T10:00:00Z","requestId":"{id}","message":{{"id":"{id}","model":"claude-sonnet-5-5","usage":{{"input_tokens":5,"output_tokens":1,"cache_read_input_tokens":{read},"cache_creation_input_tokens":{write}}}}}}}"#
        )
    };
    let payload = [line("a", 0, 995), line("b", 1000, 100), line("c", 1100, 50)]
        .map(|l| l + "\n")
        .concat();
    let dir = tempfile::tempdir().unwrap();
    let plain = dir.path().join("s.jsonl");
    let zstd_path = dir.path().join("s.jsonl.zstd");
    std::fs::write(&plain, &payload).unwrap();
    std::fs::write(&zstd_path, zstd::encode_all(payload.as_bytes(), 0).unwrap()).unwrap();

    let plain_out = session(&plain).unwrap();
    let zstd_out = session(&zstd_path).unwrap();
    assert_eq!(zstd_out["agent"], plain_out["agent"]);
    assert_eq!(zstd_out["totals"], plain_out["totals"]);
    assert_eq!(zstd_out["fixed_overhead"], plain_out["fixed_overhead"]);
    assert_eq!(zstd_out["fixed_overhead"]["first_prompt_tokens"], 1000);
    assert_eq!(
        zstd_out["fixed_overhead"]["share_of_cache_reads_at_least"],
        0.952
    );
}

#[test]
fn bundled_litellm_and_vertex_lookup_and_curated_priority() {
    let bundled = bundled_litellm().expect("bundled LiteLLM snapshot must parse");
    assert!(
        !bundled.models.is_empty(),
        "bundled snapshot must include models"
    );
    // `vertex_ai/gemini-3.6-flash` is resolved through vertex_ai/ prefix + effort stripping.
    let synthetic = LiteLlmCache {
        synced_at: "2026-11-25".into(),
        models: HashMap::from([(
            "vertex_ai/gemini-synthetic-test".into(),
            p(1.25, 1.25, 1.25, 0.125, 5.0),
        )]),
    };
    for m in [
        "vertex_ai/gemini-synthetic-test",
        "gemini-synthetic-test-xhigh",
        "gemini-synthetic-test-minimal",
    ] {
        let hit = litellm_price_lookup(&synthetic, m).expect("vertex_ai/ lookup hit");
        assert!((hit.input - 1.25).abs() < 1e-9);
    }
    assert!(litellm_price_lookup(bundled, "gemini-3.6-flash-high").is_some());

    // Bundled snapshot prices models absent from `TABLE` even without runtime sync.
    let bundled_hit = request(
        "gpt-4o",
        Tokens {
            input: 1_000_000,
            ..Default::default()
        },
    );
    assert_eq!(bundled_hit.unpriced_requests, 0);
    assert!(bundled_hit.api_price_usd > 0.0);

    // Curated `TABLE` overrides take priority over bundled LiteLLM rates.
    let argon = request(
        "gemini-pro-orchestrator",
        Tokens {
            input: 100_000,
            ..Default::default()
        },
    );
    assert_eq!(argon.unpriced_requests, 0);
    assert!((argon.cost_input - 0.40).abs() < 1e-9);
}

#[test]
fn write_litellm_cache_handles_concurrent_writes_without_leaking_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let usage_dir = dir.path().join("usage");
    let path = usage_dir.join("litellm_prices.json");
    let workers: Vec<_> = (0..8)
        .map(|i| {
            let path = path.clone();
            std::thread::spawn(move || {
                let mut models = HashMap::new();
                models.insert(format!("model-{i}"), p(1.0 + i as f64, 1.0, 1.0, 0.1, 2.0));
                let cache = LiteLlmCache {
                    synced_at: "2026-11-27".into(),
                    models,
                };
                write_litellm_cache(&path, &cache).unwrap();
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let parsed: LiteLlmCache = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    assert_eq!(parsed.synced_at, "2026-11-27");
    assert_eq!(parsed.models.len(), 1);
    let entries: Vec<_> = std::fs::read_dir(&usage_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(entries, vec!["litellm_prices.json".to_string()]);
}

#[test]
fn read_file_skips_head_hash_when_mtime_and_size_match_and_detects_edits() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("session.jsonl");
    let line1 = "{\"type\":\"assistant/message\",\"time\":1792964444792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":10,\"outputTokens\":5,\"totalTokens\":15}}}\n";
    std::fs::write(&file, line1).unwrap();

    let mut st = FileState::default();
    let (bytes1, changed1) = read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
    assert_eq!(bytes1, line1.len() as u64);
    assert!(changed1);
    assert!(st.mtime_secs.is_some());

    // Mutate `st.head` without changing the file's mtime/len: if `head_hash` ran, it would detect
    // a mismatch, reset `st`, and re-read `line1`. Because mtime+len match, `read_file_delta` skips opening.
    let saved_head = st.head.clone();
    st.head = "deadbeef".into();
    let (bytes2, changed2) = read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
    assert_eq!((bytes2, changed2), (0, false));
    assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 10);

    // Appending a line changes `len` -> falls back to `head_hash` and reads only the delta.
    st.head = saved_head;
    let line2 = "{\"type\":\"assistant/message\",\"time\":1792964445792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":20,\"outputTokens\":5,\"totalTokens\":25}}}\n";
    let mut combined = String::from(line1);
    combined.push_str(line2);
    std::fs::write(&file, &combined).unwrap();
    let (bytes3, changed3) = read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
    assert_eq!(bytes3, line2.len() as u64);
    assert!(changed3);
    assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 30);

    // Rewriting the file header (with changed mtime/len or forced stale mtime) triggers `head_hash` reset.
    st.mtime_secs = Some(0);
    let rewritten = "{\"type\":\"assistant/message\",\"time\":1792964446792,\"data\":{\"message\":{\"source\":{\"model\":\"deepseek-flash\"}},\"usage\":{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":40,\"outputTokens\":5,\"totalTokens\":45}}}\n";
    std::fs::write(&file, rewritten).unwrap();
    let (bytes4, changed4) = read_file_delta(&file, "deepseek-harness", dsh_line, &mut st).unwrap();
    assert_eq!(bytes4, rewritten.len() as u64);
    assert!(changed4);
    assert_eq!(st.rows.values().map(|t| t.input).sum::<u64>(), 40);
}

#[test]
fn usage_with_sources_parallelizes_delta_reads_and_skips_rewriting_unchanged_index() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let sessions_dir = dir.path().join("dsh_sessions");
    std::fs::create_dir_all(&sessions_dir).unwrap();

    let today = time::OffsetDateTime::now_utc().date().to_string();
    let ts_ms = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    let line = format!(
        "{{\"type\":\"assistant/message\",\"time\":{ts_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"cacheReadTokens\":0,\"cacheWriteTokens\":0,\"inputTokens\":100,\"outputTokens\":10,\"totalTokens\":110}}}}}}\n"
    );
    for i in 0..6 {
        std::fs::write(sessions_dir.join(format!("s{i}.jsonl")), &line).unwrap();
    }
    let srcs = vec![("deepseek-harness", sessions_dir.clone(), dsh_line as Parse)];

    // Cold run: reads all 6 files in parallel and writes `index.json`.
    let (first, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    assert_eq!(first["read"]["files"], 6);
    assert_eq!(first["totals"]["input"], 600);
    let index_path = state.join("usage/index.json");
    assert!(index_path.is_file());
    let first_bytes = std::fs::read(&index_path).unwrap();

    // Warm no-op run: unchanged mtime+len skips opening files and `!dirty` skips rewriting `index.json`.
    let (second, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(
        !wrote2,
        "unchanged usage scan must skip rewriting index.json"
    );
    assert_eq!(second["read"]["files"], 6);
    assert_eq!(second["read"]["new_bytes"], 0);
    assert_eq!(second["totals"]["input"], 600);
    assert_eq!(second["by_day"][0]["date"], today);
    assert_eq!(std::fs::read(&index_path).unwrap(), first_bytes);

    // Removing one session file sets `dirty` (`removed > 0`) and rewrites `index.json`.
    std::fs::remove_file(sessions_dir.join("s5.jsonl")).unwrap();
    let (third, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote3);
    assert_eq!(third["read"]["files"], 5);
    assert_eq!(third["totals"]["input"], 500);
}

#[test]
fn activity_matching_semantics_boundaries_and_precedence() {
    let rules = ActivityRules::default();

    // Segment-bounded cwd matching: `wt` matches `D:\wt\foo`, NOT `D:\Projets\newt`.
    assert!(cwd_matches(r"D:\wt\foo", "wt"));
    assert!(!cwd_matches(r"D:\Projets\newt", "wt"));
    assert!(cwd_matches("/home/user/proj/reviews/pr-1", "proj/reviews"));
    assert!(!cwd_matches(
        "/home/user/myproj/reviews/pr-1",
        "proj/reviews"
    ));

    // Branch matching: prefix (`/` or `-`), prefix after `/`, exact segment, no substring false positives.
    assert!(branch_matches("feat/337-usage", "feat/"));
    assert!(branch_matches("johan/feat/337", "feat/"));
    assert!(!branch_matches("defeat/337", "feat/"));
    assert!(branch_matches("pr-42", "pr-"));
    assert!(branch_matches("team/pr-42", "pr-"));
    assert!(!branch_matches("apr-42", "pr-"));
    assert!(branch_matches("team/spike/perf", "spike"));
    assert!(!branch_matches("team/spiked/perf", "spike"));

    // Label matching: exact or tokenized on `[-_ /:]`, no substring false positives.
    assert!(label_matches("code-reviewer", "reviewer"));
    assert!(label_matches("code-review", "review"));
    assert!(label_matches("my_pr_review:strict", "pr-review"));
    assert!(!label_matches("preview", "review"));

    // Precedence: reviewing > experimenting > building > unclassified.
    let rev_over_exp_and_build = SessionMeta {
        cwd: Some(r"D:\wt\footnote".into()),
        branch: Some("exp/cache-test".into()),
        labels: vec!["code-reviewer".into()],
    };
    assert_eq!(rules.classify(&rev_over_exp_and_build), "reviewing");

    let exp_over_build = SessionMeta {
        cwd: Some(r"D:\wt\footnote".into()),
        branch: Some("feat/337".into()),
        labels: vec!["research".into()],
    };
    assert_eq!(rules.classify(&exp_over_build), "experimenting");

    let build_only = SessionMeta {
        cwd: Some(r"D:\wt\footnote".into()),
        branch: Some("main".into()),
        labels: vec!["subagent".into()],
    };
    assert_eq!(rules.classify(&build_only), "building");

    let unclassified = SessionMeta {
        cwd: Some(r"D:\Projets\newt".into()),
        branch: Some("main".into()),
        labels: vec!["subagent".into(), "preview".into()],
    };
    assert_eq!(rules.classify(&unclassified), "unclassified");

    // Label dedup and cap at MAX_META_LABELS.
    let mut meta = SessionMeta::default();
    meta.add_label("Review");
    meta.add_label("review");
    assert_eq!(meta.labels, vec!["Review"]);
    for i in 0..32 {
        meta.add_label(&format!("tag-{i}"));
    }
    assert_eq!(meta.labels.len(), MAX_META_LABELS);
}

#[test]
fn by_activity_classifies_all_four_agents_and_matches_totals_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    let claude_sub = claude_dir.join("proj").join("subagents");
    let codex_dir = dir.path().join("codex");
    let agy_dir = dir.path().join("agy");
    let dsh_dir = dir.path().join("dsh");
    for d in [&claude_sub, &codex_dir, &agy_dir, &dsh_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let now = time::OffsetDateTime::now_utc();
    let today = now.date().to_string();
    let today_iso = format!("{today}T10:00:00Z");
    let old_date = (now.date() - time::Duration::days(30)).to_string();
    let old_iso = format!("{old_date}T10:00:00Z");
    let today_ms = now.unix_timestamp() * 1000;

    // 1. Claude Code (subagent path + non-usage metadata line + building branch + reviewing label -> reviewing)
    let claude_rev = claude_sub.join("agent-rev.jsonl");
    std::fs::write(
        &claude_rev,
        format!(
            concat!(
                "{{\"type\":\"system\",\"cwd\":\"D:\\\\wt\\\\footnote\",\"gitBranch\":\"feat/337\",\"agentType\":\"code-reviewer\"}}\n",
                "{{\"type\":\"assistant\",\"timestamp\":\"{today_iso}\",\"requestId\":\"r1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":1000,\"output_tokens\":200,\"cache_read_input_tokens\":5000,\"cache_creation_input_tokens\":400,\"cache_creation\":{{\"ephemeral_1h_input_tokens\":100}}}}}}}}\n",
                "{{\"type\":\"assistant\",\"timestamp\":\"{old_iso}\",\"requestId\":\"r-old\",\"message\":{{\"id\":\"m-old\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":9999,\"output_tokens\":999}}}}}}\n"
            ),
            today_iso = today_iso,
            old_iso = old_iso
        ),
    )
    .unwrap();

    // Check /subagents/ path recorded "subagent" label and `session()` reports `"reviewing"`.
    let mut st_sub = FileState::default();
    read_file(&claude_rev, "claude-code", claude_line, &mut st_sub).unwrap();
    assert!(st_sub.meta.labels.iter().any(|l| l == "subagent"));
    assert!(st_sub.meta.labels.iter().any(|l| l == "code-reviewer"));

    // 2. Codex (session_meta with experimenting branch & subagent source -> experimenting)
    std::fs::write(
        codex_dir.join("exp.jsonl"),
        format!(
            concat!(
                "{{\"timestamp\":\"{today_iso}\",\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/work/repo\",\"git\":{{\"branch\":\"spike/perf-eval\"}},\"source\":{{\"subagent\":\"explore\"}}}}}}\n",
                "{{\"timestamp\":\"{today_iso}\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-6.1-sol\",\"cwd\":\"/work/repo\"}}}}\n",
                "{{\"timestamp\":\"{today_iso}\",\"type\":\"token_usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":3000,\"cached_input_tokens\":1000,\"output_tokens\":300,\"cache_write_input_tokens\":50}}}}}}\n"
            ),
            today_iso = today_iso
        ),
    )
    .unwrap();

    // 3. Antigravity (SESSION_META with worktree cwd -> building)
    let agy_conv = agy_dir.join("conv-build");
    std::fs::create_dir_all(&agy_conv).unwrap();
    std::fs::write(
        agy_conv.join("transcript.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"SESSION_META\",\"workspace\":\"C:/Users/dev/worktrees/app\",\"git_branch\":\"feat/123\"}}\n",
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{today_iso}\",\"model\":\"gemini-4-neon\",\"input_tokens\":2500,\"cache_read_tokens\":8000,\"output_tokens\":450}}\n"
            ),
            today_iso = today_iso
        ),
    )
    .unwrap();

    // 4. DeepSeek Harness (session/start with non-matching cwd `newt` and `main` -> unclassified, plus unpriced model)
    std::fs::write(
        dsh_dir.join("unclassified.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"session/start\",\"time\":{today_ms},\"data\":{{\"cwd\":\"D:\\\\Projets\\\\newt\",\"branch\":\"main\"}}}}\n",
                "{{\"type\":\"assistant/message\",\"time\":{today_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"unknown-custom-model\"}}}},\"usage\":{{\"inputTokens\":700,\"outputTokens\":80,\"cacheReadTokens\":200,\"cacheWriteTokens\":20}}}}}}\n"
            ),
            today_ms = today_ms
        ),
    )
    .unwrap();

    let srcs = vec![
        ("claude-code", claude_dir.clone(), claude_line as Parse),
        ("codex", codex_dir.clone(), codex_line as Parse),
        ("antigravity", agy_dir.clone(), antigravity_line as Parse),
        ("deepseek-harness", dsh_dir.clone(), dsh_line as Parse),
    ];

    let (payload, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);

    let by_act = payload["by_activity"].as_array().unwrap();
    let mut by_name: HashMap<&str, &Value> = HashMap::new();
    for entry in by_act {
        by_name.insert(entry["activity"].as_str().unwrap(), entry);
    }
    assert_eq!(by_name.len(), 4);
    assert_eq!(by_name["reviewing"]["input"], 1000);
    assert_eq!(by_name["experimenting"]["input"], 2000); // 3000 - 1000 cached
    assert_eq!(by_name["building"]["input"], 2500);
    assert_eq!(by_name["unclassified"]["input"], 700);
    assert_eq!(by_name["unclassified"]["unpriced_requests"], 1);

    // Exact totals invariant across every integer and float field for the same days window.
    let totals = &payload["totals"];
    for field in [
        "input",
        "output",
        "cache_read",
        "cache_write_5m",
        "cache_write_1h",
        "requests",
        "unpriced_requests",
    ] {
        let sum: u64 = by_act.iter().map(|e| e[field].as_u64().unwrap()).sum();
        assert_eq!(
            sum,
            totals[field].as_u64().unwrap(),
            "integer field {field} mismatch"
        );
    }
    for field in [
        "api_price_usd",
        "cost_cache_read",
        "cost_cache_write",
        "cost_input",
        "cost_output",
    ] {
        let sum: f64 = by_act.iter().map(|e| e[field].as_f64().unwrap()).sum();
        let want = totals[field].as_f64().unwrap();
        assert!(
            (sum - want).abs() < 1e-9,
            "float field {field} mismatch: sum={sum} want={want}"
        );
    }

    // `session()` emits `"activity"` as well.
    let single = session(&agy_conv.join("transcript.jsonl")).unwrap();
    assert_eq!(single["activity"], "building");
}

#[test]
fn prompt_and_reply_text_never_affect_classification_or_enter_index_json() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    let codex_dir = dir.path().join("codex");
    let agy_dir = dir.path().join("agy/c1");
    let dsh_dir = dir.path().join("dsh");
    for d in [&claude_dir, &codex_dir, &agy_dir, &dsh_dir] {
        std::fs::create_dir_all(d).unwrap();
    }

    let now = time::OffsetDateTime::now_utc();
    let today = now.date().to_string();
    let today_iso = format!("{today}T12:00:00Z");
    let today_ms = now.unix_timestamp() * 1000;

    let secret_prompt = "SENTINEL_PROMPT_please review this experiment on feat/branch";
    let secret_reply = "SENTINEL_REPLY_code-reviewer spike benchmark audit";
    let secret_tool = "SENTINEL_TOOL_OUTPUT_review_experiment_build";

    // Claude Code: neutral cwd/branch, sensitive prompt & reply text containing metadata keywords.
    std::fs::write(
        claude_dir.join("s.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"user\",\"cwd\":\"D:\\\\Projets\\\\newt\",\"gitBranch\":\"main\",\"message\":{{\"role\":\"user\",\"content\":\"{prompt} \\\"agentType\\\":\\\"reviewer\\\"\"}}}}\n",
                "{{\"type\":\"assistant\",\"timestamp\":\"{iso}\",\"requestId\":\"r1\",\"message\":{{\"id\":\"m1\",\"model\":\"claude-sonnet-5-5\",\"content\":[{{\"type\":\"text\",\"text\":\"{reply}\"}}],\"usage\":{{\"input_tokens\":100,\"output_tokens\":20}}}}}}\n"
            ),
            prompt = secret_prompt,
            reply = secret_reply,
            iso = today_iso
        ),
    )
    .unwrap();

    // Codex: neutral session_meta, sensitive message payload.
    std::fs::write(
        codex_dir.join("s.jsonl"),
        format!(
            concat!(
                "{{\"timestamp\":\"{iso}\",\"type\":\"session_meta\",\"payload\":{{\"cwd\":\"/plain/app\",\"git\":{{\"branch\":\"main\"}}}}}}\n",
                "{{\"timestamp\":\"{iso}\",\"type\":\"response_item\",\"payload\":{{\"type\":\"message\",\"role\":\"user\",\"content\":\"{prompt}\"}}}}\n",
                "{{\"timestamp\":\"{iso}\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-6.1-sol\"}}}}\n",
                "{{\"timestamp\":\"{iso}\",\"type\":\"token_usage_record\",\"payload\":{{\"usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":20}}}}}}\n"
            ),
            prompt = secret_prompt,
            iso = today_iso
        ),
    )
    .unwrap();

    // Antigravity: USER_INPUT with tempting top-level keys (must be ignored), PLANNER_RESPONSE with text & tool_calls.
    std::fs::write(
        agy_dir.join("transcript.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"USER_INPUT\",\"role\":\"reviewer\",\"cwd\":\"/review\",\"content\":\"{prompt}\"}}\n",
                "{{\"type\":\"GENERIC\",\"role\":\"experiment\",\"content\":\"{tool}\"}}\n",
                "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"{iso}\",\"model\":\"gemini-4-neon\",\"text\":\"{reply}\",\"tool_calls\":[{{\"name\":\"run_command\",\"args\":{{\"command\":\"{tool}\"}}}}],\"input_tokens\":100,\"cache_read_tokens\":0,\"output_tokens\":20}}\n"
            ),
            prompt = secret_prompt,
            reply = secret_reply,
            tool = secret_tool,
            iso = today_iso
        ),
    )
    .unwrap();

    // DeepSeek Harness: user/message and assistant/message with tempting text in data.message.content.
    std::fs::write(
        dsh_dir.join("s.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"user/message\",\"time\":{ms},\"role\":\"reviewer\",\"data\":{{\"message\":{{\"content\":\"{prompt}\"}}}}}}\n",
                "{{\"type\":\"assistant/message\",\"time\":{ms},\"data\":{{\"message\":{{\"content\":\"{reply}\",\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"inputTokens\":100,\"outputTokens\":20,\"cacheReadTokens\":0,\"cacheWriteTokens\":0}}}}}}\n"
            ),
            ms = today_ms,
            prompt = secret_prompt,
            reply = secret_reply
        ),
    )
    .unwrap();

    let srcs = vec![
        ("claude-code", claude_dir, claude_line as Parse),
        ("codex", codex_dir, codex_line as Parse),
        (
            "antigravity",
            dir.path().join("agy"),
            antigravity_line as Parse,
        ),
        ("deepseek-harness", dsh_dir, dsh_line as Parse),
    ];

    let (payload, _) = usage_with_sources(&state, &srcs, 7).unwrap();
    let by_act = payload["by_activity"].as_array().unwrap();
    assert_eq!(by_act.len(), 1);
    assert_eq!(by_act[0]["activity"], "unclassified");
    assert_eq!(by_act[0]["requests"], 4);

    let index_text = std::fs::read_to_string(state.join("usage/index.json")).unwrap();
    for sentinel in [secret_prompt, secret_reply, secret_tool, "SENTINEL_"] {
        assert!(
            !index_text.contains(sentinel),
            "index.json must never store prompt, reply, or tool text ({sentinel})"
        );
    }
}

#[test]
fn custom_activity_rules_override_without_rereading_and_malformed_config_falls_back() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let dsh_dir = dir.path().join("dsh");
    std::fs::create_dir_all(&dsh_dir).unwrap();

    let ts_ms = time::OffsetDateTime::now_utc().unix_timestamp() * 1000;
    // Session with cwd `D:\custom\sandbox-x` and branch `feat/my-task` -> default is `building`.
    std::fs::write(
        dsh_dir.join("s.jsonl"),
        format!(
            concat!(
                "{{\"type\":\"session/start\",\"time\":{ts_ms},\"data\":{{\"cwd\":\"D:\\\\custom\\\\alpha\",\"branch\":\"feat/my-task\",\"label\":\"team-qa\"}}}}\n",
                "{{\"type\":\"assistant/message\",\"time\":{ts_ms},\"data\":{{\"message\":{{\"source\":{{\"model\":\"deepseek-flash\"}}}},\"usage\":{{\"inputTokens\":500,\"outputTokens\":50,\"cacheReadTokens\":0,\"cacheWriteTokens\":0}}}}}}\n"
            ),
            ts_ms = ts_ms
        ),
    )
    .unwrap();

    let srcs = vec![("deepseek-harness", dsh_dir, dsh_line as Parse)];

    // Cold run with default rules -> building (`feat/`).
    let (first, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    assert_eq!(first["by_activity"][0]["activity"], "building");

    // Override `activity_rules` in `<state>/usage.json`: map label `team-qa` to `reviewing` and
    // disable `building.branch` with `[]`. Must reclassify WITHOUT re-reading session files.
    std::fs::write(
        state.join("usage.json"),
        r#"{"activity_rules":{"reviewing":{"label":["team-qa"]},"building":{"branch":[]}}}"#,
    )
    .unwrap();
    let (second, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote2, "config change must not rewrite index.json");
    assert_eq!(second["read"]["new_bytes"], 0);
    assert_eq!(second["by_activity"][0]["activity"], "reviewing");

    // Now disable reviewing label override and building branch -> falls through to unclassified.
    std::fs::write(
        state.join("usage.json"),
        r#"{"activity_rules":{"reviewing":{"label":[]},"building":{"branch":[],"cwd":[],"label":[]}}}"#,
    )
    .unwrap();
    let (third, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote3);
    assert_eq!(third["read"]["new_bytes"], 0);
    assert_eq!(third["by_activity"][0]["activity"], "unclassified");

    // Malformed field types in `usage.json` fall back safely to defaults (`building`).
    std::fs::write(
        state.join("usage.json"),
        r#"{"activity_rules":{"building":{"branch":[123,null],"cwd":"not-an-array"}}}"#,
    )
    .unwrap();
    let (fourth, wrote4) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote4);
    assert_eq!(fourth["by_activity"][0]["activity"], "building");

    // Corrupted JSON in `usage.json` falls back safely to defaults without failing.
    std::fs::write(state.join("usage.json"), "{not valid json").unwrap();
    let (fifth, wrote5) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote5);
    assert_eq!(fifth["by_activity"][0]["activity"], "building");
}

/// #550: `gain --missed` reads each transcript from where the last run stopped and applies the hook rules to the
/// cached calls, so a run with no new bytes reads nothing and a rule change needs no read.
#[test]
fn gain_missed_reads_only_new_bytes_and_applies_hook_rules_from_the_cache() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let proj = home.path().join("projects/demo");
    std::fs::create_dir_all(&proj).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let ts = format!("{today}T08:00:00Z");
    let use_line = |id: &str, cmd: &str| {
        json!({"type": "assistant", "timestamp": ts, "message": {"content": [
            {"type": "tool_use", "id": id, "name": "Bash", "input": {"command": cmd}}]}})
        .to_string()
            + "\n"
    };
    let result_line = |id: &str, out: usize| {
        json!({"type": "user", "timestamp": ts, "message": {"content": [
            {"type": "tool_result", "tool_use_id": id, "content": "x".repeat(out)}]}})
        .to_string()
            + "\n"
    };
    let file = proj.join("session.jsonl");
    let body = use_line("t1", "git status")
        + &result_line("t1", 100)
        + &use_line("t2", "docker ps | sort")
        + &result_line("t2", 300);
    std::fs::write(&file, &body).unwrap();
    let append = |text: &str| {
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        f.write_all(text.as_bytes()).unwrap();
    };
    let sources = [(
        "claude-code",
        home.path().join("projects"),
        claude_line as Parse,
    )];
    let run = |covered: fn(&str, &str, &str) -> bool| {
        missed_with_sources(state.path(), &sources, 7, &today, covered)
    };
    let rules = crate::run::would_rewrite;

    let (cold, read) = run(rules);
    assert_eq!(read, body.len() as u64);
    assert_eq!(
        (
            cold["total_shell_calls"].as_u64(),
            cold["covered_calls"].as_u64()
        ),
        (Some(2), Some(1)),
        "{cold}"
    );
    assert_eq!(cold["top_uncovered"][0]["prefix"], "docker ps");
    assert_eq!(cold["top_uncovered"][0]["raw_bytes"], 300);
    let cache = std::fs::read_to_string(state.path().join("usage/missed.json")).unwrap();
    assert!(cache.contains("docker ps"), "{cache}");
    assert!(!cache.contains("\"cmd\""), "{cache}");
    assert!(!cache.contains("| sort"), "{cache}");

    // (a) No new bytes: no transcript content is read, and the report is the same.
    let (warm, read) = run(rules);
    assert_eq!(read, 0);
    assert_eq!(warm, cold);

    // (b) Appended lines are the only bytes read, and a call whose result comes in a later run still counts.
    let call = use_line("t3", "kubectl get pods | sort");
    append(&call);
    let (pending, read) = run(rules);
    assert_eq!(read, call.len() as u64);
    assert_eq!(pending["total_shell_calls"], 2, "{pending}");
    let result = result_line("t3", 50);
    append(&result);
    let (grown, read) = run(rules);
    assert_eq!(read, result.len() as u64);
    assert_eq!(grown["total_shell_calls"], 3, "{grown}");
    assert_eq!(grown["uncovered_calls"], 2, "{grown}");
    assert_eq!(grown["top_uncovered"][1]["prefix"], "kubectl get");

    // (c) Warm runs reuse the persisted `covered` bool without storing or re-running hook rules on raw commands.
    let (same, read) = run(|_, _, _| true);
    assert_eq!(read, 0);
    assert_eq!(same, grown);
    let (same_false, read) = run(|_, _, _| false);
    assert_eq!(read, 0);
    assert_eq!(same_false, grown);

    // A cache from another format is dropped and every transcript is read again once, applying the new rules.
    std::fs::write(
        state.path().join("usage/missed.json"),
        r#"{"format":0,"files":{}}"#,
    )
    .unwrap();
    let (all, read) = run(|_, _, _| true);
    assert_eq!(read, (body.len() + call.len() + result.len()) as u64);
    assert_eq!(
        (
            all["covered_calls"].as_u64(),
            all["uncovered_calls"].as_u64()
        ),
        (Some(3), Some(0)),
        "{all}"
    );
    std::fs::write(
        state.path().join("usage/missed.json"),
        r#"{"format":2,"files":{}}"#,
    )
    .unwrap();
    let (again, read) = run(rules);
    assert_eq!(read, (body.len() + call.len() + result.len()) as u64);
    assert_eq!(again, grown);
}

/// #550: commands with a credential, several lines or over 1 KiB never reach `usage/missed.json`; the calls still
/// count, with the rewrite check answered when they were read, on cold and warm runs.
#[test]
fn gain_missed_cache_never_stores_secret_multiline_or_long_commands() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let proj = home.path().join("projects/demo");
    std::fs::create_dir_all(&proj).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let ts = format!("{today}T08:00:00Z");
    let long = format!("echo --cover LONG_SENTINEL_{}", "y".repeat(1100));
    let cmds = [
        "git status".to_string(),
        "curl --cover -H 'Authorization: Bearer abcdefgh12345678BEARERSECRET' https://x".into(),
        "git push https://oauth2:glpat-ABCDEFGHIJ0123456789xyz@gitlab.com/a/b.git".into(),
        "cat <<'EOF' > notes.txt --cover\nHEREDOC_BODY_SENTINEL\nEOF".into(),
        long,
    ];
    let mut body = String::new();
    for (i, cmd) in cmds.iter().enumerate() {
        body += &(json!({"type": "assistant", "timestamp": ts, "message": {"content": [
            {"type": "tool_use", "id": format!("t{i}"), "name": "Bash", "input": {"command": cmd}}]}})
        .to_string()
            + "\n");
        body += &(json!({"type": "user", "timestamp": ts, "message": {"content": [
            {"type": "tool_result", "tool_use_id": format!("t{i}"), "content": "x".repeat(10 * (i + 1))}]}})
        .to_string()
            + "\n");
    }
    std::fs::write(proj.join("session.jsonl"), &body).unwrap();
    let sources = [(
        "claude-code",
        home.path().join("projects"),
        claude_line as Parse,
    )];
    let rules: fn(&str, &str, &str) -> bool = |cmd, _, _| cmd.contains("--cover");
    let run = || missed_with_sources(state.path(), &sources, 7, &today, rules);
    let cache_path = state.path().join("usage/missed.json");
    let check_cache = || {
        let cache = std::fs::read_to_string(&cache_path).unwrap();
        for planted in [
            "\"cmd\"",
            "BEARERSECRET",
            "Authorization",
            "glpat-",
            "HEREDOC_BODY_SENTINEL",
            "LONG_SENTINEL",
        ] {
            assert!(!cache.contains(planted), "{planted} leaked into {cache}");
        }
        assert!(cache.contains("\"prefix\":\"git status\""), "{cache}");
        assert!(cache.contains("\"covered\":true"), "{cache}");
        assert!(cache.contains("\"covered\":false"), "{cache}");
    };

    let (cold, read) = run();
    assert_eq!(read, body.len() as u64);
    check_cache();
    assert_eq!(cold["total_shell_calls"], 5, "{cold}");
    assert_eq!(cold["covered_calls"], 3, "{cold}");
    assert_eq!(cold["uncovered_calls"], 2, "{cold}");
    // Uncovered: `git status` (10 bytes) and `git push` with the token (30 bytes).
    assert_eq!(cold["uncovered_bytes"], 40, "{cold}");
    assert_eq!(cold["top_uncovered"][0]["prefix"], "git push", "{cold}");
    assert_eq!(cold["top_uncovered"][0]["raw_bytes"], 30, "{cold}");

    let (warm, read) = run();
    assert_eq!(read, 0);
    assert_eq!(warm, cold);
    check_cache();
}

/// #550: a `usage/missed.json` that is a link, too large or from another format is ignored and rebuilt, and a
/// link is never followed.
#[test]
fn gain_missed_ignores_linked_oversized_or_old_caches() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let proj = home.path().join("projects/demo");
    std::fs::create_dir_all(&proj).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let ts = format!("{today}T08:00:00Z");
    let body = json!({"type": "assistant", "timestamp": ts, "message": {"content": [
        {"type": "tool_use", "id": "a", "name": "Bash", "input": {"command": "git status"}}]}})
    .to_string()
        + "\n"
        + &json!({"type": "user", "timestamp": ts, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "a", "content": "xyz"}]}})
        .to_string()
        + "\n";
    std::fs::write(proj.join("session.jsonl"), &body).unwrap();
    let sources = [(
        "claude-code",
        home.path().join("projects"),
        claude_line as Parse,
    )];
    let run = || missed_with_sources(state.path(), &sources, 7, &today, crate::run::would_rewrite);
    let usage = state.path().join("usage");
    let cache_path = usage.join("missed.json");

    let (cold, read) = run();
    assert_eq!(read, body.len() as u64);
    let good = std::fs::read(&cache_path).unwrap();
    assert!(read_missed_index(&cache_path, MISSED_INDEX_MAX_BYTES).is_some());
    // Over the cap: ignored.
    assert!(read_missed_index(&cache_path, good.len() as u64 - 1).is_none());
    assert!(read_missed_index(&cache_path, good.len() as u64).is_some());

    // A format-1 or format-2 cache that still holds a raw command is dropped, and the rebuild leaves the command out.
    for old_fmt in [1, 2] {
        std::fs::write(
            &cache_path,
            format!(
                r#"{{"format":{old_fmt},"files":{{"x":{{"offset":0,"head":"","calls":[{{"day":"","tool":"Bash","prefix":"curl","cmd":"curl OLD_FORMAT_SECRET","bytes":1}}]}}}}}}"#
            ),
        )
        .unwrap();
        let (again, read) = run();
        assert_eq!(read, body.len() as u64);
        assert_eq!(again, cold);
        let rebuilt = std::fs::read_to_string(&cache_path).unwrap();
        assert!(!rebuilt.contains("OLD_FORMAT_SECRET"), "{rebuilt}");
        assert!(!rebuilt.contains("\"cmd\""), "{rebuilt}");
    }

    // A link to a valid cache elsewhere is not followed: every transcript is read again and the target is kept.
    let outside = state.path().join("outside.json");
    std::fs::write(&outside, &good).unwrap();
    std::fs::remove_file(&cache_path).unwrap();
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&outside, &cache_path);
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&outside, &cache_path);
    if linked.is_err() {
        // Windows without the symlink privilege: the reader's link check is covered by `no_links` tests.
        return;
    }
    assert!(read_missed_index(&cache_path, MISSED_INDEX_MAX_BYTES).is_none());
    let (linked_run, read) = run();
    assert_eq!(read, body.len() as u64);
    assert_eq!(linked_run, cold);
    assert_eq!(std::fs::read(&outside).unwrap(), good);
}

/// The typed `--missed` reader gives what the `Value` reader gives on every line it accepts (#550).
#[test]
fn missed_typed_reader_matches_the_value_reader_on_odd_lines() {
    let lines: &[(&str, &str)] = &[
        (
            "claude-code",
            r#"{"timestamp":"2026-11-02T10:00:00Z","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":{"command":"git status"}},{"type":"tool_use","id":"b","name":"PowerShell","input":{"CommandLine":"ls"}}]}}"#,
        ),
        (
            "claude-code",
            r#"{"timestamp":null,"created_at":"2026-11-02T10:00:00Z","message":{"content":[{"type":"tool_use","id":"a","name":"Bash","input":"git status"},{"type":"tool_use","id":"b","name":"Bash","input":["git status"]},7,"x"]}}"#,
        ),
        (
            "claude-code",
            r#"{"created_at":"2026-11-02T10:00:00Z","message":{"content":[{"type":"tool_result","tool_use_id":"a","content":"hé\n\"q\""},{"type":"tool_result","tool_use_id":"b","content":[{"type":"text","text":"ab","text":"abcd"},{"type":"image","source":{"data":"zz"}},"text",{"text":5}]},{"type":"tool_result","tool_use_id":"c","content":{"text":"x"}}]}}"#,
        ),
        (
            "claude-code",
            r#"{"timestamp":5,"message":{"content":"tool_use"}}"#,
        ),
        ("claude-code", r#"["tool_use",{"message":1}]"#),
        ("claude-code", r#""tool_use""#),
        (
            "claude-code",
            r#"{"timestamp":"2026-1","message":{"content":[{"type":"tool_use","id":"a","name":7,"input":{"command":"ls"}}]}}"#,
        ),
        (
            "codex",
            r#"{"timestamp":"2026-11-02T10:00:00Z","payload":{"type":"function_call","call_id":"c1","name":"exec_command","arguments":"{\"cmd\":\"git status\"}"}}"#,
        ),
        (
            "codex",
            r#"{"payload":{"type":"function_call","call_id":"c1","name":"shell","arguments":{"command":["bash","-lc","ls"]}}}"#,
        ),
        (
            "codex",
            r#"{"payload":{"type":"custom_tool_call","call_id":"c1","name":"exec","arguments":null,"input":"ls"}}"#,
        ),
        (
            "codex",
            r#"{"payload":{"type":"custom_tool_call","call_id":"c1","name":"exec","input":"ls -la"}}"#,
        ),
        (
            "codex",
            r#"{"payload":{"type":"function_call_output","call_id":"c1","output":[{"text":"abc"},{"text":"d"}]}}"#,
        ),
        (
            "codex",
            r#"{"payload":{"type":"function_call_output","call_id":"c1","output":{"text":"abc"}}}"#,
        ),
        ("codex", r#"{"payload":"function_call"}"#),
        (
            "antigravity",
            r#"{"type":"PLANNER_RESPONSE","step_index":3,"created_at":"2026-11-02T10:00:00Z","tool_calls":[1,{"name":"run_command","args":{"CommandLine":"\"git diff\""}},{"name":"run_command","args":{"command":"kubectl get pods"}},{"name":"view_file","args":{"command":"x"}}]}"#,
        ),
        (
            "antigravity",
            r#"{"type":"PLANNER_RESPONSE","step_index":-1,"tool_calls":[{"name":"bash","args":{"command":"ls"}}]}"#,
        ),
        (
            "antigravity",
            r#"{"type":"PLANNER_RESPONSE","step_index":2.0,"tool_calls":[{"name":"bash","args":{"command":"ls"}}]}"#,
        ),
        (
            "antigravity",
            r#"{"type":"GENERIC","step_index":4,"content":"diff --git a b\n"}"#,
        ),
        (
            "antigravity",
            r#"{"type":"GENERIC","step_index":5,"content":[{"text":"ab"}]}"#,
        ),
    ];
    for &(agent, line) in lines {
        let typed = missed_line_typed(agent, line.as_bytes())
            .unwrap_or_else(|| panic!("typed reader refused: {line}"));
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(typed, missed_line_value(agent, &v), "line: {line}");
    }
    // A repeated key is refused by the typed reader and left to the `Value` reader.
    let dup = r#"{"message":{"content":[{"type":"tool_use","type":"tool_result","tool_use_id":"a","content":"xy"}]}}"#;
    assert!(missed_line_typed("claude-code", dup.as_bytes()).is_none());
    let mut st = MissedFileState::default();
    st.pending.insert(
        "a".into(),
        MissedCall {
            day: String::new(),
            tool: "Bash".into(),
            prefix: "ls".into(),
            covered: false,
            bytes: 0,
        },
    );
    scan_missed_line(
        "claude-code",
        dup.as_bytes(),
        &mut st,
        crate::run::would_rewrite,
    );
    assert_eq!(st.calls.len(), 1);
    assert_eq!(st.calls[0].bytes, 2);
    // Spot values, so the table above cannot pass by both sides being empty.
    let first = missed_line_typed("claude-code", lines[0].1.as_bytes()).unwrap();
    assert_eq!(first.date.as_deref(), Some("2026-11-02"));
    assert_eq!(first.events.len(), 2);
    let results = missed_line_typed("claude-code", lines[2].1.as_bytes()).unwrap();
    assert_eq!(
        results.events[0],
        MissedEvent::Result {
            id: "a".into(),
            bytes: "hé\n\"q\"".len() as u64
        }
    );
    assert_eq!(
        results.events[1],
        MissedEvent::Result {
            id: "b".into(),
            bytes: 4
        }
    );
    let agy = missed_line_typed("antigravity", lines[14].1.as_bytes()).unwrap();
    assert_eq!(
        agy.events,
        vec![
            MissedEvent::Call {
                id: "5".into(),
                tool: "run_command".into(),
                cmd: "git diff".into()
            },
            MissedEvent::Call {
                id: "6".into(),
                tool: "run_command".into(),
                cmd: "kubectl get pods".into()
            },
        ]
    );
}

fn usage_snapshot(state: &Path) -> BTreeMap<String, (u64, std::time::SystemTime, Vec<u8>)> {
    let root = state.join("usage");
    let mut out = BTreeMap::new();
    if !root.exists() {
        return out;
    }
    for entry in walkdir::WalkDir::new(&root)
        .into_iter()
        .filter_map(Result::ok)
    {
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(&root) else {
            continue;
        };
        let rel_key = rel.to_string_lossy().replace('\\', "/");
        let meta = std::fs::metadata(entry.path()).unwrap();
        let mtime = meta.modified().unwrap_or(std::time::UNIX_EPOCH);
        let bytes = std::fs::read(entry.path()).unwrap();
        out.insert(rel_key, (meta.len(), mtime, bytes));
    }
    out
}

fn snapshot_diff(
    before: &BTreeMap<String, (u64, std::time::SystemTime, Vec<u8>)>,
    after: &BTreeMap<String, (u64, std::time::SystemTime, Vec<u8>)>,
) -> (Vec<String>, u64) {
    let mut changed = Vec::new();
    let mut bytes_written = 0u64;
    for (k, (len, mtime, bytes)) in after {
        let is_changed = match before.get(k) {
            Some((blen, bmtime, bbytes)) => blen != len || bmtime != mtime || bbytes != bytes,
            None => true,
        };
        if is_changed {
            changed.push(k.clone());
            bytes_written += *len;
        }
    }
    (changed, bytes_written)
}

#[test]
#[ignore = "synthetic 1,000-transcript benchmark; run with FOOTNOTE_RUN_BENCHES=1 in --release"]
fn bench_usage_index_growth() {
    use std::io::Write;

    if std::env::var_os("FOOTNOTE_RUN_BENCHES").is_none_or(|v| v != "1") {
        return;
    }
    if cfg!(debug_assertions) {
        eprintln!("bench_usage_index_growth: skipped in debug build; run with --release");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude/projects/bench");
    std::fs::create_dir_all(&claude_dir).unwrap();

    let today = time::OffsetDateTime::now_utc().date();
    let mut expected_in_window_requests = 0u64;
    let num_files = 1000usize;
    let lines_per_file = 260usize;

    for i in 0..num_files {
        let age = (i % 120) as i64;
        let date = (today - time::Duration::days(age)).to_string();
        if age < 7 {
            expected_in_window_requests += lines_per_file as u64;
        }
        let path = claude_dir.join(format!("session-{i:04}.jsonl"));
        let mut buf = String::with_capacity(lines_per_file * 260);
        for j in 0..lines_per_file {
            buf.push_str(&format!(
                "{{\"type\":\"assistant\",\"timestamp\":\"{date}T10:00:00.000Z\",\"requestId\":\"req_011C{i:04}X{j:04}abcdef\",\"message\":{{\"id\":\"msg_01{i:04}Y{j:04}abcdef\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_input_tokens\":500,\"cache_creation_input_tokens\":50}}}}}}\n"
            ));
        }
        std::fs::write(&path, buf).unwrap();
    }

    let srcs = vec![("claude-code", claude_dir.clone(), claude_line as Parse)];

    // Cold run
    let before_cold = usage_snapshot(&state);
    let t0 = std::time::Instant::now();
    let (cold_v, cold_wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
    let after_cold = usage_snapshot(&state);
    let (cold_files, cold_bytes) = snapshot_diff(&before_cold, &after_cold);
    assert!(cold_wrote);
    assert_eq!(cold_v["totals"]["requests"], expected_in_window_requests);

    let is_sharded = state.join("usage/files").is_dir();

    // Warm runs (5x)
    let mut warm_times = Vec::new();
    let mut warm_files_max = 0usize;
    let mut warm_bytes_max = 0u64;
    for _ in 0..5 {
        let before = usage_snapshot(&state);
        let t = std::time::Instant::now();
        let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
        warm_times.push(t.elapsed().as_secs_f64() * 1000.0);
        let after = usage_snapshot(&state);
        let (files, bytes) = snapshot_diff(&before, &after);
        assert!(!wrote);
        assert_eq!(v["totals"]["requests"], expected_in_window_requests);
        warm_files_max = warm_files_max.max(files.len());
        warm_bytes_max = warm_bytes_max.max(bytes);
    }
    warm_times.sort_by(|a, b| a.total_cmp(b));
    let warm_med = warm_times[warm_times.len() / 2];

    // 1-transcript growth runs (5x)
    let live_path = claude_dir.join("session-0000.jsonl");
    let today_str = today.to_string();
    let mut growth_times = Vec::new();
    let mut growth_files_last = 0usize;
    let mut growth_bytes_last = 0u64;
    for step in 0..5 {
        let extra = format!(
            "{{\"type\":\"assistant\",\"timestamp\":\"{today_str}T11:00:0{step}.000Z\",\"requestId\":\"req_011CGROW{step:04}abcdef\",\"message\":{{\"id\":\"msg_01GROW{step:04}abcdef\",\"model\":\"claude-sonnet-5-5\",\"usage\":{{\"input_tokens\":100,\"output_tokens\":20,\"cache_read_input_tokens\":500,\"cache_creation_input_tokens\":50}}}}}}\n"
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(&live_path)
            .unwrap()
            .write_all(extra.as_bytes())
            .unwrap();
        expected_in_window_requests += 1;

        let before = usage_snapshot(&state);
        let t = std::time::Instant::now();
        let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
        growth_times.push(t.elapsed().as_secs_f64() * 1000.0);
        let after = usage_snapshot(&state);
        let (files, bytes) = snapshot_diff(&before, &after);
        assert!(wrote);
        assert_eq!(v["totals"]["requests"], expected_in_window_requests);
        growth_files_last = files.len();
        growth_bytes_last = bytes;
    }
    growth_times.sort_by(|a, b| a.total_cmp(b));
    let growth_med = growth_times[growth_times.len() / 2];

    // Config change run
    std::fs::write(
        state.join("usage.json"),
        r#"{"activity_rules":{"reviewing":{"label":["bench-review"]}}}"#,
    )
    .unwrap();
    let before_cfg = usage_snapshot(&state);
    let t_cfg = std::time::Instant::now();
    let (cfg_v, cfg_wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    let cfg_ms = t_cfg.elapsed().as_secs_f64() * 1000.0;
    let after_cfg = usage_snapshot(&state);
    let (cfg_files, cfg_bytes) = snapshot_diff(&before_cfg, &after_cfg);
    assert!(!cfg_wrote);
    assert_eq!(cfg_v["totals"]["requests"], expected_in_window_requests);

    let manifest_bytes = std::fs::metadata(state.join("usage/index.json"))
        .map(|m| m.len())
        .unwrap_or(0);
    println!(
        "bench_usage_index_growth (sharded={is_sharded}, files={num_files}, lines={lines_per_file}):\n  cold:   {cold_ms:.2} ms, files_written={}, bytes_written={cold_bytes}\n  warm:   median {warm_med:.2} ms, max_files_written={warm_files_max}, max_bytes_written={warm_bytes_max}\n  growth: median {growth_med:.2} ms, files_written={growth_files_last}, bytes_written={growth_bytes_last}\n  config: {cfg_ms:.2} ms, files_written={}, bytes_written={cfg_bytes}\n  index.json size: {manifest_bytes} bytes",
        cold_files.len(),
        cfg_files.len()
    );

    if is_sharded {
        assert_eq!(warm_files_max, 0);
        assert_eq!(cfg_files.len(), 0);
        assert_eq!(growth_files_last, 2);
        assert!(
            growth_bytes_last < 512 * 1024,
            "expected growth bytes < 512 KiB, got {growth_bytes_last}"
        );
    }
}

fn claude_assistant_line(id: &str, req: &str, date: &str, input: u64, text: &str) -> String {
    format!(
        "{{\"type\":\"assistant\",\"timestamp\":\"{date}T10:00:00.000Z\",\"requestId\":\"{req}\",\"message\":{{\"id\":\"{id}\",\"model\":\"claude-sonnet-5-5\",\"content\":[{{\"type\":\"text\",\"text\":\"{text}\"}}],\"usage\":{{\"input_tokens\":{input},\"output_tokens\":20}}}}}}\n"
    )
}

#[test]
fn usage_index_is_a_manifest_and_each_transcript_has_its_own_shard() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let sentinel = "SENTINEL_SECRET_PROMPT_AND_REPLY_TEXT";
    let f1 = claude_dir.join("s1.jsonl");
    let f2 = claude_dir.join("s2.jsonl");
    std::fs::write(
        &f1,
        claude_assistant_line("m1", "r1", &today, 100, sentinel),
    )
    .unwrap();
    std::fs::write(
        &f2,
        claude_assistant_line("m2", "r2", &today, 200, sentinel),
    )
    .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["totals"]["input"], 300);

    let index_text = std::fs::read_to_string(state.join("usage/index.json")).unwrap();
    let manifest: Manifest = serde_json::from_str(&index_text).unwrap();
    assert_eq!(manifest.layout, LAYOUT);
    assert_eq!(manifest.format, FORMAT);
    assert_eq!(manifest.entries.len(), 2);
    for forbidden in ["\"recent\"", "\"rows\"", "\"head\"", sentinel] {
        assert!(
            !index_text.contains(forbidden),
            "index.json must not contain {forbidden}"
        );
    }

    let files_dir = state.join("usage/files");
    let shard_names: std::collections::BTreeSet<String> = std::fs::read_dir(&files_dir)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let expected: std::collections::BTreeSet<String> = [&f1, &f2]
        .into_iter()
        .map(|p| shard_filename(&p.to_string_lossy()))
        .collect();
    assert_eq!(shard_names, expected);

    for (_, (_, _, bytes)) in usage_snapshot(&state) {
        let text = String::from_utf8_lossy(&bytes);
        assert!(
            !text.contains(sentinel),
            "no file under state/usage may store prompt/reply/tool text"
        );
    }
}

#[test]
fn a_warm_run_and_a_config_change_rewrite_no_usage_file() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    std::fs::write(
        claude_dir.join("s1.jsonl"),
        claude_assistant_line("m1", "r1", &today, 100, "x"),
    )
    .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    let snap1 = usage_snapshot(&state);

    let (warm, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote2);
    assert_eq!(warm["totals"]["input"], 100);
    assert_eq!(usage_snapshot(&state), snap1);

    std::fs::write(
        state.join("usage.json"),
        r#"{"activity_rules":{"reviewing":{"label":["custom"]}}}"#,
    )
    .unwrap();
    let (cfg, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote3);
    assert_eq!(cfg["totals"]["input"], 100);
    assert_eq!(usage_snapshot(&state), snap1);
}

#[test]
fn one_grown_transcript_rewrites_only_its_shard_and_the_manifest() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    let f2 = claude_dir.join("s2.jsonl");
    let line1 = claude_assistant_line("m1", "r1", &today, 100, "a");
    std::fs::write(&f1, &line1).unwrap();
    std::fs::write(&f2, claude_assistant_line("m2", "r2", &today, 200, "b")).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    let before = usage_snapshot(&state);

    // Append a duplicate of m1|r1 plus a new m3|r3 to f1.
    let extra = format!(
        "{}{}",
        line1,
        claude_assistant_line("m3", "r3", &today, 50, "c")
    );
    std::fs::OpenOptions::new()
        .append(true)
        .open(&f1)
        .unwrap()
        .write_all(extra.as_bytes())
        .unwrap();

    let (v, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote2);
    assert_eq!(v["read"]["new_bytes"], extra.len() as u64);
    assert_eq!(v["totals"]["requests"], 3);
    assert_eq!(v["totals"]["input"], 350);

    let after = usage_snapshot(&state);
    let (changed, _) = snapshot_diff(&before, &after);
    let mut expected = vec![
        "index.json".to_string(),
        format!("files/{}", shard_filename(&f1.to_string_lossy())),
    ];
    expected.sort();
    assert_eq!(changed, expected);
}

#[test]
fn shards_outside_the_days_window_are_not_loaded_and_a_wider_window_counts_them() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date();
    let old_date = (today - time::Duration::days(30)).to_string();
    let today_str = today.to_string();
    let f_old = claude_dir.join("old.jsonl");
    let f_new = claude_dir.join("new.jsonl");
    std::fs::write(
        &f_old,
        claude_assistant_line("m1", "r1", &old_date, 400, "old"),
    )
    .unwrap();
    std::fs::write(
        &f_new,
        claude_assistant_line("m2", "r2", &today_str, 100, "new"),
    )
    .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (cold, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    assert_eq!(cold["totals"]["input"], 100);

    // Corrupt the out-of-window shard on disk.
    let old_shard = shard_path(&state.join("usage/files"), &f_old.to_string_lossy());
    std::fs::write(&old_shard, b"{not valid json").unwrap();
    let snap_corrupt = usage_snapshot(&state);

    // Narrow window (days=7) must NOT load or repair the out-of-window shard.
    let (narrow, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote2);
    assert_eq!(narrow["totals"]["input"], 100);
    assert_eq!(usage_snapshot(&state), snap_corrupt);

    // Wider window (days=60) loads the old shard, sees corruption, re-reads only that file, and gets exact totals.
    let (wide, wrote3) = usage_with_sources(&state, &srcs, 60).unwrap();
    assert!(wrote3);
    assert_eq!(wide["totals"]["input"], 500);
    assert_eq!(wide["totals"]["requests"], 2);
}

#[test]
fn a_corrupt_missing_or_foreign_shard_rereads_only_that_transcript() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    let f2 = claude_dir.join("s2.jsonl");
    let f1_content = claude_assistant_line("m1", "r1", &today, 100, "a");
    std::fs::write(&f1, &f1_content).unwrap();
    std::fs::write(&f2, claude_assistant_line("m2", "r2", &today, 200, "b")).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    let index_bytes = std::fs::read(state.join("usage/index.json")).unwrap();
    let sp1 = shard_path(&state.join("usage/files"), &f1.to_string_lossy());

    // 1. Corrupt shard
    std::fs::write(&sp1, b"garbage").unwrap();
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["read"]["new_bytes"], f1_content.len() as u64);
    assert_eq!(v["totals"]["input"], 300);
    assert_eq!(
        std::fs::read(state.join("usage/index.json")).unwrap(),
        index_bytes
    );

    // 2. Deleted shard
    std::fs::remove_file(&sp1).unwrap();
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["read"]["new_bytes"], f1_content.len() as u64);
    assert_eq!(v["totals"]["input"], 300);
    assert_eq!(
        std::fs::read(state.join("usage/index.json")).unwrap(),
        index_bytes
    );

    // 3. Foreign key or wrong prices in shard
    let mut raw: Value = serde_json::from_slice(&std::fs::read(&sp1).unwrap()).unwrap();
    raw["key"] = json!("other/path.jsonl");
    std::fs::write(&sp1, serde_json::to_vec(&raw).unwrap()).unwrap();
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["read"]["new_bytes"], f1_content.len() as u64);
    assert_eq!(v["totals"]["input"], 300);
    assert_eq!(
        std::fs::read(state.join("usage/index.json")).unwrap(),
        index_bytes
    );
}

#[test]
fn a_corrupt_index_is_rebuilt_from_the_transcripts_and_stale_shards_are_swept() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    std::fs::write(
        claude_dir.join("s1.jsonl"),
        claude_assistant_line("m1", "r1", &today, 120, "a"),
    )
    .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, _) = usage_with_sources(&state, &srcs, 7).unwrap();

    let files_dir = state.join("usage/files");
    let orphan = files_dir.join(format!("{}.json", "a".repeat(64)));
    let temp_file = files_dir.join(".tmp-concurrent-writer");
    std::fs::write(&orphan, b"{}").unwrap();
    std::fs::write(&temp_file, b"keep").unwrap();
    std::fs::write(state.join("usage/index.json"), b"{corrupt").unwrap();

    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["totals"]["input"], 120);
    assert!(!orphan.exists(), "orphan shard must be swept on rebuild");
    assert!(temp_file.exists(), "non-shard temp file must be left alone");
}

#[test]
fn a_linked_index_or_shard_is_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(state.join("usage/files")).unwrap();
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    std::fs::write(&f1, claude_assistant_line("m1", "r1", &today, 100, "a")).unwrap();
    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];

    let target = dir.path().join("outside-target.json");
    std::fs::write(&target, b"ORIGINAL").unwrap();

    let make_symlink = |src: &Path, dst: &Path| -> std::io::Result<()> {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(src, dst)
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(src, dst)
        }
    };

    let index_path = state.join("usage/index.json");
    if make_symlink(&target, &index_path).is_err() {
        // Symlink creation may require privilege on Windows; skip cleanly.
        return;
    }
    assert!(usage_with_sources(&state, &srcs, 7).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL");

    std::fs::remove_file(&index_path).unwrap();
    let (_, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);

    let sp = shard_path(&state.join("usage/files"), &f1.to_string_lossy());
    std::fs::remove_file(&sp).unwrap();
    if make_symlink(&target, &sp).is_err() {
        return;
    }
    assert!(usage_with_sources(&state, &srcs, 7).is_err());
    assert_eq!(std::fs::read(&target).unwrap(), b"ORIGINAL");
}

#[test]
fn a_legacy_monolithic_index_is_migrated_without_rereading_or_losing_totals() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    let line1 = claude_assistant_line("m1", "r1", &today, 150, "a");
    std::fs::write(&f1, &line1).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (mut expected, _) = usage_with_sources(&state, &srcs, 7).unwrap();

    // Reconstruct a legacy layout-0 monolithic Index from the shard, remove files/, plant a stale shard.
    let files_dir = state.join("usage/files");
    let sp = shard_path(&files_dir, &f1.to_string_lossy());
    let shard: Shard = serde_json::from_slice(&std::fs::read(&sp).unwrap()).unwrap();
    let legacy = Index {
        prices: shard.prices,
        format: shard.format,
        files: BTreeMap::from([(shard.key, shard.state)]),
    };
    std::fs::remove_dir_all(&files_dir).unwrap();
    std::fs::create_dir_all(&files_dir).unwrap();
    let orphan = files_dir.join(format!("{}.json", "b".repeat(64)));
    std::fs::write(&orphan, b"{}").unwrap();
    std::fs::write(
        state.join("usage/index.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();

    let (mut migrated, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(migrated["read"]["new_bytes"], 0);
    expected["read"]["ms"] = json!(0);
    migrated["read"]["ms"] = json!(0);
    expected["read"]["new_bytes"] = json!(0);
    assert_eq!(migrated, expected);
    assert!(!orphan.exists());

    // Second run is a warm no-op.
    let (_, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote2);

    // RECENT dedup keys survived migration: re-appending m1|r1 is not double-counted.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&f1)
        .unwrap()
        .write_all(line1.as_bytes())
        .unwrap();
    let (after_dup, _) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert_eq!(after_dup["totals"]["requests"], 1);
    assert_eq!(after_dup["totals"]["input"], 150);
}

#[test]
fn a_legacy_index_with_another_format_is_rebuilt_not_migrated() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(state.join("usage")).unwrap();
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    let line1 = claude_assistant_line("m1", "r1", &today, 150, "a");
    std::fs::write(&f1, &line1).unwrap();

    let legacy = Index {
        prices: PRICES.to_string(),
        format: FORMAT.saturating_sub(1),
        files: BTreeMap::new(),
    };
    std::fs::write(
        state.join("usage/index.json"),
        serde_json::to_vec(&legacy).unwrap(),
    )
    .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["read"]["new_bytes"], line1.len() as u64);
    assert_eq!(v["totals"]["input"], 150);
}

#[test]
fn a_removed_transcript_loses_its_entry_and_its_shard() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    let f2 = claude_dir.join("s2.jsonl");
    std::fs::write(&f1, claude_assistant_line("m1", "r1", &today, 100, "a")).unwrap();
    std::fs::write(&f2, claude_assistant_line("m2", "r2", &today, 200, "b")).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, _) = usage_with_sources(&state, &srcs, 7).unwrap();
    let before = usage_snapshot(&state);
    let sp1 = shard_path(&state.join("usage/files"), &f1.to_string_lossy());
    let sp2_rel = format!("files/{}", shard_filename(&f2.to_string_lossy()));

    std::fs::remove_file(&f1).unwrap();
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote);
    assert_eq!(v["totals"]["input"], 200);
    assert!(!sp1.exists());

    let after = usage_snapshot(&state);
    assert_eq!(after.get(&sp2_rel), before.get(&sp2_rel));
}

#[test]
fn transcripts_past_the_retention_horizon_are_evicted_and_come_back_whole_when_appended() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date();
    let today_str = today.to_string();
    let f1 = claude_dir.join("aged.jsonl");
    std::fs::write(&f1, claude_assistant_line("m1", "r1", &today_str, 100, "a")).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);
    let sp = shard_path(&state.join("usage/files"), &f1.to_string_lossy());
    assert!(sp.exists());

    // Backdate file mtime to 401 days ago (past RETENTION_DAYS = 400).
    let old_time = std::time::SystemTime::now()
        - std::time::Duration::from_secs((RETENTION_DAYS + 1) * 86_400);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&f1)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let (evicted, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote2);
    assert_eq!(evicted["read"]["files"], 0);
    assert_eq!(evicted["totals"]["requests"], 0);
    assert!(!sp.exists());

    // Next run is a clean warm no-op.
    let (warm, wrote3) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote3);
    assert_eq!(warm["read"]["new_bytes"], 0);

    // Appending refreshes mtime -> file is read whole from byte 0, each request counted once.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&f1)
        .unwrap()
        .write_all(claude_assistant_line("m2", "r2", &today_str, 200, "b").as_bytes())
        .unwrap();
    let (back, wrote4) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote4);
    assert_eq!(back["totals"]["requests"], 2);
    assert_eq!(back["totals"]["input"], 300);
    assert!(sp.exists());
}

#[test]
fn a_window_longer_than_the_horizon_keeps_older_transcripts() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let old_date = (time::OffsetDateTime::now_utc().date() - time::Duration::days(450)).to_string();
    let f1 = claude_dir.join("deep.jsonl");
    std::fs::write(&f1, claude_assistant_line("m1", "r1", &old_date, 333, "a")).unwrap();
    let old_time = std::time::SystemTime::now() - std::time::Duration::from_secs(450 * 86_400);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&f1)
        .unwrap()
        .set_modified(old_time)
        .unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (v, wrote) = usage_with_sources(&state, &srcs, 500).unwrap();
    assert!(wrote);
    assert_eq!(v["totals"]["input"], 333);
    assert_eq!(v["read"]["files"], 1);
}

#[test]
fn limits_come_from_the_manifest_when_the_shard_is_not_loaded() {
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let codex_dir = dir.path().join("codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let now = time::OffsetDateTime::now_utc();
    let old_date = (now.date() - time::Duration::days(30)).to_string();
    let future_reset = now.unix_timestamp() + 3600;
    let f1 = codex_dir.join("rollout.jsonl");
    std::fs::write(
        &f1,
        format!(
            concat!(
                "{{\"timestamp\":\"{old_date}T10:00:00Z\",\"type\":\"turn_context\",\"payload\":{{\"model\":\"gpt-6.1-sol\"}}}}\n",
                "{{\"timestamp\":\"{old_date}T10:00:00Z\",\"type\":\"token_usage_record\",\"payload\":{{\"response_id\":\"r1\",\"usage\":{{\"input_tokens\":100,\"cached_input_tokens\":0,\"output_tokens\":10}}}}}}\n",
                "{{\"timestamp\":\"{old_date}T10:01:00Z\",\"type\":\"event_msg\",\"payload\":{{\"type\":\"token_count\",\"rate_limits\":{{\"primary\":{{\"used_percent\":42.0,\"window_minutes\":300,\"resets_at\":{future_reset}}}}}}}}}\n"
            ),
            old_date = old_date,
            future_reset = future_reset
        ),
    )
    .unwrap();

    let srcs = vec![("codex", codex_dir, codex_line as Parse)];
    let (_, wrote1) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(wrote1);

    // Corrupt the out-of-window shard so we prove limits are read from the manifest, not the shard.
    let sp = shard_path(&state.join("usage/files"), &f1.to_string_lossy());
    std::fs::write(&sp, b"{corrupt").unwrap();

    let (v, wrote2) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote2);
    let current = v["limits"]["current"].as_array().unwrap();
    assert_eq!(current.len(), 1);
    assert_eq!(current[0]["agent"], "codex");
    assert_eq!(current[0]["used_percent"], 42.0);
}

#[test]
fn a_half_written_last_line_does_not_rewrite_the_shard_every_run() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let state = dir.path().join("state");
    let claude_dir = dir.path().join("claude");
    std::fs::create_dir_all(&claude_dir).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let f1 = claude_dir.join("s1.jsonl");
    std::fs::write(&f1, claude_assistant_line("m1", "r1", &today, 100, "a")).unwrap();

    let srcs = vec![("claude-code", claude_dir, claude_line as Parse)];
    let (_, _) = usage_with_sources(&state, &srcs, 7).unwrap();

    // Append a partial line with no trailing newline.
    std::fs::OpenOptions::new()
        .append(true)
        .open(&f1)
        .unwrap()
        .write_all(b"{\"type\":\"assistant\",\"partial\":true")
        .unwrap();

    // First run observes the new mtime and records it once.
    let (_, _) = usage_with_sources(&state, &srcs, 7).unwrap();
    let snap = usage_snapshot(&state);

    // Second run with the same half-written tail must rewrite zero files.
    let (v, wrote) = usage_with_sources(&state, &srcs, 7).unwrap();
    assert!(!wrote);
    assert_eq!(v["totals"]["input"], 100);
    assert_eq!(usage_snapshot(&state), snap);
}

#[test]
fn shard_names_are_the_sha256_of_the_transcript_path() {
    let key = r"C:\Users\dev\.claude\projects\demo\s1.jsonl";
    let name = shard_filename(key);
    assert!(is_shard_filename(&name));
    assert_eq!(
        name,
        format!("{}.json", footnote_core::hash(key.as_bytes()))
    );
    assert!(!is_shard_filename("index.json"));
    assert!(!is_shard_filename(".tmp123"));
    assert!(!is_shard_filename(&format!("{}.json", "G".repeat(64))));
}

#[test]
fn gain_missed_never_persists_raw_command_text_and_drops_format_2_cache() {
    let home = tempfile::tempdir().unwrap();
    let state = tempfile::tempdir().unwrap();
    let proj = home.path().join("projects/demo");
    std::fs::create_dir_all(&proj).unwrap();
    let today = time::OffsetDateTime::now_utc().date().to_string();
    let ts = format!("{today}T08:00:00Z");
    let body = json!({"type": "assistant", "timestamp": ts, "message": {"content": [
        {"type": "tool_use", "id": "c1", "name": "Bash", "input": {"command": "git status --short --arg-sentinel"}},
        {"type": "tool_use", "id": "c2", "name": "Bash", "input": {"command": "curl --flag-sentinel https://example.com/private-path"}}
    ]}})
    .to_string()
        + "\n"
        + &json!({"type": "user", "timestamp": ts, "message": {"content": [
            {"type": "tool_result", "tool_use_id": "c1", "content": "ok"},
            {"type": "tool_result", "tool_use_id": "c2", "content": "hello world"}
        ]}})
        .to_string()
        + "\n";
    std::fs::write(proj.join("session.jsonl"), &body).unwrap();
    let sources = [(
        "claude-code",
        home.path().join("projects"),
        claude_line as Parse,
    )];
    let cache_path = state.path().join("usage/missed.json");
    std::fs::create_dir_all(cache_path.parent().unwrap()).unwrap();
    std::fs::write(
        &cache_path,
        r#"{"format":2,"files":{"x":{"offset":0,"head":"","calls":[{"day":"","tool":"Bash","prefix":"git status","cmd":"git status OLD_FMT2_SENTINEL","bytes":1}]}}}"#,
    )
    .unwrap();

    let (cold, read) =
        missed_with_sources(state.path(), &sources, 7, &today, crate::run::would_rewrite);
    assert_eq!(read, body.len() as u64);
    assert_eq!(cold["total_shell_calls"], 2);
    let cache = std::fs::read_to_string(&cache_path).unwrap();
    for leaked in [
        "\"cmd\"",
        "--short",
        "--arg-sentinel",
        "--flag-sentinel",
        "private-path",
        "example.com",
        "OLD_FMT2_SENTINEL",
    ] {
        assert!(!cache.contains(leaked), "{leaked} leaked into {cache}");
    }
    assert!(
        cache.contains(&format!("\"format\":{MISSED_FORMAT}")),
        "{cache}"
    );
    assert!(cache.contains("\"prefix\":\"git status\""), "{cache}");
    assert!(cache.contains("\"prefix\":\"curl\""), "{cache}");
    assert!(cache.contains("\"covered\":true"), "{cache}");
    assert!(cache.contains("\"covered\":false"), "{cache}");
}

#[test]
fn sync_prices_rejects_http_private_ips_and_unsafe_redirects() {
    use std::io::{Read, Write};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&hits);
    std::thread::spawn(move || {
        for mut conn in listener.incoming().flatten() {
            seen.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 512];
            let _ = conn.read(&mut buf);
            let _ = conn
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
        }
    });

    // Plaintext HTTP must be rejected before connecting even when loopback is permitted.
    assert!(fetch_prices_from(&format!("http://127.0.0.1:{port}/prices.json"), true).is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 0);

    for bad in [
        "http://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json",
        "https://127.0.0.1/prices.json",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.1/prices.json",
        "https://192.168.1.1/prices.json",
        "https://[::1]/prices.json",
        "https://user:pass@example.com/prices.json",
    ] {
        assert!(fetch_prices_from(bad, false).is_err(), "accepted: {bad}");
    }

    // Simulated redirect hops from the HTTPS catalog URL must reject HTTP downgrades and private/loopback targets.
    let base =
        url::Url::parse("https://raw.githubusercontent.com/BerriAI/litellm/main/prices.json")
            .unwrap();
    for loc in [
        "http://raw.githubusercontent.com/prices.json",
        "https://169.254.169.254/latest/meta-data/",
        "https://127.0.0.1/prices.json",
        "https://10.0.0.1/prices.json",
    ] {
        let hopped = base.join(loc).unwrap();
        assert!(
            validate_prices_url(&hopped, false).is_err(),
            "unsafe redirect accepted: {hopped}"
        );
    }
    let ok = base.join("https://models.litellm.ai/prices.json").unwrap();
    assert!(validate_prices_url(&ok, false).is_ok());

    #[cfg(not(feature = "library"))]
    {
        for loc in [
            "http://models.litellm.ai/prices.json",
            "https://169.254.169.254/latest/meta-data/",
            "https://127.0.0.1/prices.json",
            "https://10.0.0.1/prices.json",
        ] {
            assert!(
                crate::usage::pricing::http_fallback::resolve_redirect_hop(&base, loc, false)
                    .is_err(),
                "fallback allowed redirect: {loc}"
            );
        }
        assert!(
            crate::usage::pricing::http_fallback::resolve_redirect_hop(
                &base,
                "https://models.litellm.ai/prices.json",
                false
            )
            .is_ok()
        );
    }
}

#[test]
fn read_delta_rejects_directory_and_non_regular_file() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("subdir");
    std::fs::create_dir(&sub).unwrap();

    let mut st = FileState::default();
    let mut seen = false;
    let err = read_delta(&sub, &mut st, |_, _| seen = true).unwrap_err();
    assert!(
        err.to_string().contains("regular file"),
        "unexpected error for directory: {err:#}"
    );
    assert!(!seen);

    #[cfg(unix)]
    {
        let fifo = dir.path().join("pipe.jsonl");
        let status = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(status.success(), "mkfifo failed");
        let mut st = FileState::default();
        let mut seen = false;
        let err = read_delta(&fifo, &mut st, |_, _| seen = true).unwrap_err();
        assert!(
            err.to_string().contains("regular file"),
            "unexpected error for FIFO: {err:#}"
        );
        assert!(!seen);
    }
}

#[test]
fn read_delta_rejects_symlink_and_junction() {
    let dir = tempfile::tempdir().unwrap();
    let target_dir = dir.path().join("target");
    std::fs::create_dir(&target_dir).unwrap();
    let target_file = target_dir.join("session.jsonl");
    std::fs::write(&target_file, b"{\"ok\":1}\n").unwrap();

    // Seed state from the real file so a cached fast-path check would match if `no_links` were skipped.
    let mut cached = FileState::default();
    let (bytes, changed) = read_delta(&target_file, &mut cached, |_, _| {}).unwrap();
    assert_eq!(bytes, 9);
    assert!(changed);

    #[cfg(windows)]
    {
        let junc = dir.path().join("junc");
        let status = std::process::Command::new("cmd")
            .args(["/C", "mklink", "/J"])
            .arg(&junc)
            .arg(&target_dir)
            .status()
            .unwrap();
        assert!(status.success(), "mklink /J failed");

        let via_junc = junc.join("session.jsonl");
        for (label, path, st) in [
            ("junction leaf", junc.as_path(), FileState::default()),
            (
                "file under junction",
                via_junc.as_path(),
                FileState::default(),
            ),
            ("cached file under junction", via_junc.as_path(), cached),
        ] {
            let mut st = st;
            let mut seen = false;
            let err = read_delta(path, &mut st, |_, _| seen = true).unwrap_err();
            assert!(
                err.to_string().contains("symlinks/reparse points"),
                "unexpected error for {label}: {err:#}"
            );
            assert!(!seen, "callback ran for {label}");
        }
    }

    #[cfg(unix)]
    {
        let link_file = dir.path().join("link.jsonl");
        let link_dir = dir.path().join("link_dir");
        std::os::unix::fs::symlink(&target_file, &link_file).unwrap();
        std::os::unix::fs::symlink(&target_dir, &link_dir).unwrap();

        let via_dir = link_dir.join("session.jsonl");
        for (label, path, st) in [
            ("file symlink", link_file.as_path(), FileState::default()),
            ("cached file symlink", link_file.as_path(), cached),
            (
                "file under dir symlink",
                via_dir.as_path(),
                FileState::default(),
            ),
        ] {
            let mut st = st;
            let mut seen = false;
            let err = read_delta(path, &mut st, |_, _| seen = true).unwrap_err();
            assert!(
                err.to_string().contains("symlinks/reparse points"),
                "unexpected error for {label}: {err:#}"
            );
            assert!(!seen, "callback ran for {label}");
        }
    }
}
